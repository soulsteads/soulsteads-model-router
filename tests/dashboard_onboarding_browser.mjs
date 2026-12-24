import assert from "node:assert/strict";
import { readFileSync, writeFileSync } from "node:fs";
import { pathToFileURL } from "node:url";
import { join } from "node:path";

const [origin] = process.argv.slice(2);
const fixture = JSON.parse(readFileSync(0, "utf8"));
const playwrightModule = process.env.SOULSTEADS_PLAYWRIGHT_MODULE;
const { chromium } = await import(playwrightModule ? pathToFileURL(playwrightModule).href : "playwright");
const browser = await chromium.launch({ executablePath: process.env.SOULSTEADS_CHROMIUM, chromiumSandbox: process.env.SOULSTEADS_CHROMIUM_SANDBOX === "1" });

try {
  const context = await browser.newContext({ viewport: { width: 375, height: 800 } });
  const page = await context.newPage();
  const errors = [];
  page.on("pageerror", (error) => errors.push(String(error)));
  await page.route(`${origin}/dashboard/auth-options`, (route) => route.fulfill({ status: 503 }), { times: 1 });
  await page.goto(`${origin}/dashboard`);
  await page.getByText("Could not load the sign-in options. Reload to try again.", {exact: true}).waitFor();
  assert.equal(await page.locator("#operator-fields").evaluate((fieldset) => fieldset.disabled), true);
  assert.equal(await page.locator("#operator-submit").isDisabled(), true);
  await page.reload();
  await page.getByRole("heading", { name: "Create the first owner account" }).waitFor();
  assert.equal(await page.locator('#setup-code').evaluate(code => !!(code.compareDocumentPosition(document.querySelector('#username')) & Node.DOCUMENT_POSITION_FOLLOWING)), true);
  await page.getByText("Where to find the enrollment code", {exact:true}).click();
  await page.getByText("The code is not an inference API key.", {exact:false}).waitFor();
  await page.getByText("Where to find the enrollment code", {exact:true}).click();
  await page.getByLabel("Sign-in method").selectOption("password");
  assert.equal(await page.locator("#operator-notice").textContent(), "");
  assert.equal(await page.locator("#operator-fields").evaluate((fieldset) => fieldset.disabled), false);
  assert.equal(await page.getByRole("button", {name: "Create account"}).isEnabled(), true);
  assert.equal(await page.getByLabel("One-time enrollment code").inputValue(), "");
  assert.equal(await page.getByLabel("Username").inputValue(), "");
  assert.equal(await page.getByLabel("Password", {exact:true}).inputValue(), "");
  if (process.env.SOULSTEADS_AUTH_SCREENSHOT_DIR) {
    await page.screenshot({path:join(process.env.SOULSTEADS_AUTH_SCREENSHOT_DIR,"router-enrollment.png"),fullPage:true});
  }
  await page.getByLabel("One-time enrollment code").fill(fixture.code);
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
  const catalog = page.getByRole("region", {name: "Model route draft"});
  const catalogButton = page.getByRole("button", {name: "Draft model route changes"});
  await catalogButton.click();
  const operation = catalog.getByRole("combobox", {name: "Change type", exact: true});
  const queue = catalog.getByRole("button", {name: "Queue change", exact: true});
  const validateCatalog = catalog.getByRole("button", {name: "Validate route draft", exact: true});
  const exportCatalog = catalog.getByLabel("Validated route changes", {exact: true});
  const check = await page.request.get(status);
  const originalCatalog = await check.json();
  await catalog.getByLabel("Backend name", {exact: true}).fill("extra-backend");
  await catalog.getByLabel("Server URL", {exact: true}).fill("http://127.0.0.1:1/v1");
  await catalog.getByLabel("Exact model ID", {exact: true}).fill("fixture-model");
  await catalog.getByLabel("Tested context limit", {exact: true}).fill("4096");
  await catalog.getByLabel("Supports streaming", {exact: true}).check();
  await queue.click();
  await operation.selectOption("add_mapping");
  await catalog.getByRole("combobox", {name: "Model alias", exact: true}).selectOption("local-chat");
  await catalog.getByRole("combobox", {name: "Backend route", exact: true}).selectOption("extra-backend");
  await queue.click();
  await validateCatalog.click();
  await catalog.getByText("Route draft validated. Nothing was applied.", {exact: true}).waitFor();
  assert.match(await exportCatalog.inputValue(), /extra-backend/);

  await operation.selectOption("remove_backend");
  await catalog.getByRole("combobox", {name: "Backend route", exact: true}).selectOption("extra-backend");
  await queue.click();
  assert.equal(await exportCatalog.isVisible(), false);
  await validateCatalog.click();
  await catalog.getByText(/unknown route in alias/i).waitFor();
  await catalog.getByRole("button", {name: "Undo last queued change"}).click();
  await operation.selectOption("remove_mapping");
  await catalog.getByRole("combobox", {name: "Model alias", exact: true}).selectOption("local-chat");
  await catalog.getByRole("combobox", {name: "Backend route", exact: true}).selectOption("extra-backend");
  await queue.click();
  await operation.selectOption("remove_backend");
  await catalog.getByRole("combobox", {name: "Backend route", exact: true}).selectOption("extra-backend");
  await queue.click();
  await validateCatalog.click();
  await catalog.getByText("Route draft validated. Nothing was applied.", {exact: true}).waitFor();
  const currentCatalog = await (await page.request.get(status)).json();
  assert.deepEqual(currentCatalog.alias_catalog, originalCatalog.alias_catalog);
  assert.deepEqual(Object.keys(currentCatalog.routes), Object.keys(originalCatalog.routes));
  assert.equal(currentCatalog.audit.policy_generation, originalCatalog.audit.policy_generation);
  await catalog.getByRole("button", {name: "Discard route draft"}).click();

  const activePolicyCard = page.locator(".routing-policy").filter({has: page.getByRole("heading", {name: "smart-chat", exact: true})});
  await activePolicyCard.getByText("Detailed selection order", {exact: true}).click();
  const map = page.getByRole("list", { name: "Selection order for smart-chat" });
  assert.deepEqual(await map.getByRole("heading", { level: 4 }).allTextContents(), ["Ordered rules", "Local decision model", "Default target"]);
  // A policy containing withheld match text cannot be silently copied.
  await activePolicyCard.getByRole("button", {name: "Start replacement draft"}).click();
  const replacement = page.getByRole("region", {name: "Routing policy draft"});
  assert.match(await replacement.innerText(), /Current rules and private guidance are not copied/);
  assert.equal(await replacement.getByRole("group", {name: "Rule 1", exact: true}).count(), 0);
  await replacement.getByRole("button", {name: "Discard draft"}).click();

  // A mode-only edit must round-trip the real policy through the validator.
  const readValidatedPolicy = async (editor, alias) => {
    await editor.getByRole("button", { name: "Validate draft" }).click();
    await editor.getByText("Draft validated. Nothing was applied.").waitFor();
    const exported = await editor.getByLabel("Validated config fragment").inputValue();
    return JSON.parse(exported).routing_policies[alias];
  };
  const openCopy = async (alias) => {
    const card = page.locator(".routing-policy").filter({ has: page.getByRole("heading", { name: alias, exact: true }) });
    await card.getByRole("button", { name: "Edit visual draft" }).click();
    return page.getByRole("region", { name: "Routing policy draft" });
  };
  const expectedJudge = { decision_model: "local-chat", decision_targets: ["smart-small"], decision_timeout_seconds: 7 };
  const modeDraft = await openCopy("copyable-chat");
  const active = await readValidatedPolicy(modeDraft, "copyable-chat");
  assert.deepEqual(active, { mode: "active", default_target: "local-chat", rules: [], ...expectedJudge });
  await modeDraft.getByLabel("Visual routing mode", { exact: true }).selectOption("shadow");
  const shadow = await readValidatedPolicy(modeDraft, "copyable-chat");
  assert.deepEqual(shadow, { ...active, mode: "shadow" }, "changing mode must not remove the judge");
  await modeDraft.getByRole("button", { name: "Discard draft" }).click();

  const shadowDraft = await openCopy("copyable-shadow");
  const shadowExport = await readValidatedPolicy(shadowDraft, "copyable-shadow");
  assert.deepEqual(shadowExport, shadow, "reopening a configured shadow policy retains its judge");
  await shadowDraft.getByLabel("Configure local decision model").uncheck();
  assert.deepEqual(await readValidatedPolicy(shadowDraft, "copyable-shadow"), {
    mode: "shadow", default_target: "local-chat", rules: [],
  }, "explicitly removing the judge clears its settings");
  await shadowDraft.getByRole("button", { name: "Discard draft" }).click();

  // Exercise lossless hydration using a synthetic observational status
  // response. Leave the real server policy intact and never validate this
  // synthetic projection against production data.
  await page.route(status, async route => {
    const response = await route.fetch();
    const snapshot = await response.json();
    const p = snapshot.routing_policies["smart-chat"].projection;
    p.rules = [{id: "visual-only", target: "smart-small", when: {
      user_text: null, credential_classes: ["test"], endpoints: ["chat"], stream: false,
      tools: false, image: null, min_input_bytes: 0, max_input_bytes: 1000
    }}];
    p.decision_model = null;
    p.decision_targets = [];
    p.decision_timeout_seconds = 10;
    p.decision_prompt_sha256 = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
    p.default_target = "local-chat";
    await route.fulfill({response, json: snapshot});
  }, {times: 1});
  await page.getByRole("button", {name: "Refresh"}).click();
  await activePolicyCard.getByRole("button", {name: "Edit visual draft"}).click();
  const copied = page.getByRole("region", {name: "Routing policy draft"});
  assert.match(await copied.innerText(), /Draft copied from the current visible configuration/);
  const copiedRule = copied.getByRole("group", {name: "Rule 1", exact: true});
  assert.equal(await copiedRule.getByLabel("Rule ID").inputValue(), "visual-only");
  assert.equal(await copiedRule.getByLabel("Target", {exact: true}).inputValue(), "smart-small");
  assert.equal(await copiedRule.getByLabel("Endpoint").inputValue(), "chat");
  assert.equal(await copiedRule.getByLabel("Minimum request bytes").inputValue(), "0");
  assert.equal(await copiedRule.getByLabel("Tools").inputValue(), "false");
  await page.route(status, async route => {
    const response = await route.fetch();
    const snapshot = await response.json();
    snapshot.routing_policies["smart-chat"].policy_sha256 = "c".repeat(64);
    snapshot.audit.policy_sha256 = "d".repeat(64);
    await route.fulfill({response, json: snapshot});
  }, {times: 1});
  await page.getByRole("button", {name: "Refresh"}).click();
  await copied.getByText(/This policy changed after you copied it/).waitFor();
  assert.equal(await copied.getByRole("button", {name: "Validate draft"}).isDisabled(), true);
  await copied.getByRole("button", {name: "Discard draft"}).click();
  await page.getByRole("button", {name: "Refresh"}).click();
  await activePolicyCard.getByRole("button", {name: "Start replacement draft"}).waitFor();

  await page.getByRole("button", { name: "New routing policy draft" }).click();
  const draft = page.getByRole("region", { name: "Routing policy draft" });
  await draft.getByLabel("Virtual alias").fill("smart-chat");
  await draft.getByLabel("Visual default target", {exact:true}).selectOption("local-chat");
  assert.equal(await draft.getByLabel("Default target", {exact:true}).inputValue(), "local-chat");
  await draft.getByRole("button", { name: "Validate draft" }).click();
  await draft.getByText(/already exists.*replacement draft/i).waitFor();
  assert.equal(await draft.getByRole("button", { name: "Download YAML" }).isVisible(), false);
  assert.equal(await draft.getByLabel("Validated config fragment").isVisible(), false);
  await draft.getByLabel("Virtual alias").fill("draft-policy");
  await draft.getByLabel("Default target", {exact:true}).selectOption("local-chat");
  await draft.getByRole("button", { name: "Add rule" }).click();
  const first = draft.getByRole("group", { name: "Rule 1", exact: true });
  await first.getByLabel("Rule ID").fill("tools");
  await first.getByLabel("Target", { exact: true }).selectOption("smart-large");
  await first.getByLabel("Tools").selectOption("true");
  await draft.getByRole("button", { name: "Add rule" }).click();
  const second = draft.getByRole("group", { name: "Rule 2", exact: true });
  await second.getByLabel("Rule ID").fill("simple");
  await second.getByLabel("Target", { exact: true }).selectOption("smart-small");
  await second.getByLabel("Tools").selectOption("false");
  const visual = draft.getByRole("region", { name: "Visual routing editor" });
  await visual.getByLabel("Visual target for rule 2").selectOption("smart-large");
  assert.equal(await second.getByLabel("Target", { exact: true }).inputValue(), "smart-large");
  await visual.getByLabel("Visual target for rule 2").selectOption("smart-small");
  assert.equal(await second.getByLabel("Target", { exact: true }).inputValue(), "smart-small");
  await visual.getByRole("group", { name: "Visual rule 2 controls" }).getByRole("button", { name: "Earlier" }).click();
  assert.match(await visual.innerText(), /Rule 1[\s\S]*simple[\s\S]*smart-small[\s\S]*Rule 2[\s\S]*tools[\s\S]*smart-large/i);
  assert.equal(await draft.getByRole("group", { name: "Rule 1", exact: true }).getByLabel("Rule ID").inputValue(), "simple");
  // Add/remove controls change the same draft, without a separate policy writer.
  await visual.getByRole("button", { name: "Add route rule" }).click();
  const thirdRule = draft.getByRole("group", { name: "Rule 3", exact: true });
  const thirdId = thirdRule.getByLabel("Rule ID");
  await thirdId.fill("temporary");
  assert.equal(await thirdId.evaluate(node => node === document.activeElement), true);
  await visual.getByRole("group", { name: "Visual rule 3 controls" }).getByRole("button", { name: "Remove rule" }).click();
  assert.equal(await thirdRule.count(), 0, "the first click after editing the rule removes it");
  await draft.getByLabel("Configure local decision model").check();
  const judge = draft.getByLabel("Decision model", { exact: true });
  assert.equal(await judge.getByRole("option", { name: /fixture-cloud/ }).count(), 0, "the judge cannot be a cloud alias");
  await judge.selectOption("local-chat");
  await draft.getByLabel("Decision candidates", { exact: true }).selectOption(["smart-small", "fixture-cloud"]);
  await draft.getByLabel("Operator guidance").fill("Prefer local for straightforward tasks.\nPreserve line breaks.");
  const previewRequests = [];
  const recordPreviewRequest = (request) => previewRequests.push(request.method());
  page.on("request", recordPreviewRequest);
  await draft.getByRole("button", { name: "Preview draft", exact: true }).click();
  const draftMap = draft.getByRole("list", { name: "Selection order for draft-policy" });
  assert.match(await draftMap.innerText(), /#1 simple[\s\S]*#2 tools[\s\S]*Cloud candidates\s+fixture-cloud/);
  assert.match(await draftMap.locator('[aria-current="step"]').innerText(), /simple/);
  await draft.getByLabel(/Tools for draft-policy simulation/).check();
  assert.match(await draftMap.locator('[aria-current="step"]').innerText(), /tools/);
  assert.deepEqual(previewRequests, [], "draft preview does not contact the router or a provider");
  page.off("request", recordPreviewRequest);
  assert.equal(await draft.getByRole("button", { name: "Download YAML" }).isVisible(), false);
  await page.getByRole("button", { name: "Refresh" }).click();
  assert.equal(await draft.getByLabel("Virtual alias").inputValue(), "draft-policy");
  await draft.getByRole("button", { name: "Validate draft" }).click();
  await draft.getByText("Draft validated. Nothing was applied.", { exact: true }).waitFor();
  const exported = JSON.parse(await draft.getByLabel("Validated config fragment").inputValue()).routing_policies["draft-policy"];
  assert.equal(exported.default_target, "local-chat");
  assert.equal(exported.decision_model, "local-chat");
  assert.deepEqual([...exported.decision_targets].sort(), ["fixture-cloud", "smart-small"]);
  assert.equal(exported.decision_prompt, "Prefer local for straightforward tasks.\nPreserve line breaks.");
  assert.deepEqual(exported.rules.map(({ id, when, target }) => [id, when.tools, target]), [["simple", false, "smart-small"], ["tools", true, "smart-large"]]);
  const download = page.waitForEvent("download");
  await draft.getByRole("button", { name: "Download YAML" }).click();
  await (await download).saveAs("verified-draft.yaml");
  // Real validation succeeded above. Substitute only the next observational
  // snapshot to exercise drift without changing the fixture router policy.
  await page.route(status, async (route) => {
    const response = await route.fetch();
    const snapshot = await response.json();
    delete snapshot.routing_authoring.targets["fixture-cloud"];
    snapshot.audit.policy_sha256 = "a".repeat(64);
    await route.fulfill({ response, json: snapshot });
  }, { times: 1 });
  await page.getByRole("button", { name: "Refresh" }).click();
  await page.getByText("Connected", { exact: true }).waitFor();
  assert.equal(await draft.getByLabel("Validated config fragment").isVisible(), false, "a changed snapshot invalidates the old validation");
  assert.equal(await draft.getByRole("button", { name: "Download YAML" }).isVisible(), false);
  assert.equal(await draftMap.isVisible(), false, "changed configuration clears the preview");
  assert.match(await draft.getByLabel("Decision candidates", { exact: true }).innerText(), /fixture-cloud · no longer configured/);
  assert.equal(await draft.getByLabel("Operator guidance").inputValue(), exported.decision_prompt);
  await page.getByRole("button", { name: "Refresh" }).click();
  await page.getByText("Connected", { exact: true }).waitFor();
  await page.route(status, async (route) => {
    const response = await route.fetch();
    const snapshot = await response.json();
    snapshot.routing_authoring.targets["smart-small"] = "copilot";
    snapshot.audit.policy_sha256 = "b".repeat(64);
    await route.fulfill({ response, json: snapshot });
  }, { times: 1 });
  await page.getByRole("button", { name: "Refresh" }).click();
  await draft.getByText(/smart-small.*Cloud \/ copilot/).first().waitFor({ state: "attached" });
  const confirmProviders = draft.getByRole("button", { name: "Confirm updated providers" });
  assert.equal(await confirmProviders.isVisible(), true);
  assert.equal(await draft.getByRole("button", { name: "Validate draft" }).isDisabled(), true);
  assert.equal(await draft.getByRole("button", { name: "Download YAML" }).isVisible(), false);
  await confirmProviders.click();
  assert.equal(await draft.getByRole("button", { name: "Validate draft" }).isEnabled(), true);
  await page.getByRole("button", { name: "Refresh" }).click();
  await confirmProviders.waitFor({ state: "visible" });
  await confirmProviders.click();
  await draft.getByLabel("Configure local decision model").uncheck();
  assert.equal(await draft.getByLabel("Validated config fragment").isVisible(), false);
  await draft.getByRole("button", { name: "Validate draft" }).click();
  await draft.getByText("Draft validated. Nothing was applied.", { exact: true }).waitFor();
  const deterministic = JSON.parse(await draft.getByLabel("Validated config fragment").inputValue()).routing_policies["draft-policy"];
  assert.equal("decision_model" in deterministic, false);
  assert.equal(await page.evaluate(() => document.documentElement.scrollWidth), 375);

  const source = readFileSync("policy.yaml", "utf8");
  writeFileSync("policy.yaml", source.replace("2026-12-01", "browser-v2"));
  await page.getByRole("button", { name: "Review staged changes" }).click();
  const review = page.locator("#reload-host");
  await review.getByText(/browser-v2/).waitFor();
  for (const label of ["Active", "Staged"]) {
    const comparison = review.getByRole("list", { name: `Selection order for ${label}: smart-chat` });
    assert.deepEqual(await comparison.getByRole("heading", { level: 4 }).allTextContents(),
      ["Ordered rules", "Local decision model", "Default target"]);
    assert.equal(await comparison.getByText("smart-large", { exact: true }).first().isVisible(), true);
  }
  const snapshot = () => page.evaluate(async () => (await (await fetch("/dashboard/status")).json()).routing_policies["smart-chat"].projection.version);
  assert.equal(await snapshot(), "2026-12-01");
  await review.getByRole("button", { name: "Activate reviewed changes" }).click();
  await review.getByText(/Verified active generation/).waitFor();
  assert.equal(await snapshot(), "browser-v2");
  writeFileSync("policy.yaml", source);
  await page.getByRole("button", { name: "Review staged changes" }).click();
  await review.getByRole("button", { name: "Activate reviewed changes" }).click();
  await review.getByText(/Verified active generation/).waitFor();
  assert.equal(await snapshot(), "2026-12-01");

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
  // Hold genuine response delivery so the old document remains mounted after
  // logout. A delayed validation must not be able to restore draft data there.
  function barrier() {
    let release;
    const wait = new Promise(resolve => { release = resolve; });
    return {wait, release};
  }
  const validationReady = barrier(), releaseValidation = barrier(), validationDone = barrier();
  const logoutReady = barrier(), releaseLogout = barrier(), logoutDone = barrier();
  const refreshReady = barrier(), releaseRefresh = barrier(), refreshDone = barrier();
  const heldRefresh = async route => {
    try {
      const reply = await route.fetch();
      refreshReady.release(reply.status());
      await releaseRefresh.wait;
      await route.fulfill({response: reply});
    } finally { refreshDone.release(); }
  };
  await page.route(status, heldRefresh);
  await page.route(`${origin}/dashboard/catalog/validate`, async route => {
    try {
      const reply = await route.fetch();
      validationReady.release(reply.status());
      await releaseValidation.wait;
      await route.fulfill({response: reply});
    } finally { validationDone.release(); }
  });
  await page.route(`${origin}/dashboard/logout`, async route => {
    try {
      const reply = await route.fetch();
      logoutReady.release(reply.status());
      await releaseLogout.wait;
      await route.fulfill({response: reply});
    } finally { logoutDone.release(); }
  });
  await catalogButton.click();
  await catalog.getByLabel("Backend name", {exact: true}).fill("logout-fixture");
  await catalog.getByLabel("Server URL", {exact: true}).fill("http://127.0.0.1:1/v1");
  await catalog.getByLabel("Exact model ID", {exact: true}).fill("fixture-model");
  await catalog.getByLabel("Tested context limit", {exact: true}).fill("4096");
  await queue.click();
  await validateCatalog.click();
  try {
    assert.equal(await validationReady.wait, 200);
    await page.getByRole("button", { name: "Refresh" }).click();
    assert.equal(await refreshReady.wait, 200);
    const signOutButton = page.getByRole("button", { name: "Sign out" });
    await signOutButton.click();
    assert.equal(await logoutReady.wait, 204);
    releaseRefresh.release();
    await refreshDone.wait;
    await page.getByText("Connected", {exact: true}).waitFor();
    assert.equal(await signOutButton.isDisabled(), true, "An older status reply must not reopen sign-out admission");
    assert.equal(await catalog.count(), 0, "Logout must retire the draft before navigation");
    assert.equal(await catalogButton.isVisible(), false);
    releaseValidation.release();
    await validationDone.wait;
    assert.equal(await exportCatalog.count(), 0, "Delayed validation must not restore the draft export");
  } finally {
    releaseRefresh.release();
    releaseValidation.release();
    releaseLogout.release();
  }
  await logoutDone.wait;
  await page.unroute(status, heldRefresh);
  await page.getByRole("heading", { name: "Sign in" }).waitFor();
  assert.equal(await page.getByLabel("One-time enrollment code").isVisible(), false);
  assert.equal((await context.cookies(`${origin}/dashboard`)).length, 0);
  await page.getByLabel("Sign-in method").selectOption("password");
  assert.equal(await page.locator("#operator-notice").textContent(), "");
  assert.equal(await page.locator("#operator-fields").evaluate((fieldset) => fieldset.disabled), false);
  assert.equal(await page.getByRole("button", {name: "Sign in"}).isEnabled(), true);
  assert.equal(await page.getByLabel("Username").inputValue(), "");
  assert.equal(await page.getByLabel("Password", {exact:true}).inputValue(), "");
  if (process.env.SOULSTEADS_AUTH_SCREENSHOT_DIR) {
    await page.screenshot({path:join(process.env.SOULSTEADS_AUTH_SCREENSHOT_DIR,"router-sign-in.png"),fullPage:true});
  }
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
