"use strict";

(async () => {
  const setup = document.body.hasAttribute("data-first-run");
  const byId = (id) => document.getElementById(id);
  const form = byId("operator-form");
  const fields = byId("operator-fields");
  const username = byId("username");
  const password = byId("password");
  const code = byId("setup-code");
  const key = byId("operator-key");
  const method = byId("operator-method");
  const notice = byId("operator-notice");
  const configureField = (input, enabled) => {
    input.required = enabled;
    input.disabled = !enabled;
    input.hidden = !enabled;
    const label = document.querySelector(`label[for="${input.id}"]`);
    if (label) label.hidden = !enabled;
    if (!enabled) input.value = "";
  };
  const update = () => {
    const passwordMode = method.value !== "key";
    byId("operator-submit").textContent = setup
      ? (method.value === "password" ? "Create account" : "Complete setup") : "Sign in";
    configureField(username, passwordMode);
    configureField(password, passwordMode);
    configureField(code, setup);
    configureField(key, !setup && !passwordMode);
    byId("setup-fields").hidden = !setup;
    byId("operator-key-input").hidden = setup || passwordMode;
  };
  let pending;
  byId("operator-heading").textContent = setup ? "Create the first owner account" : "Sign in";
  byId("operator-description").textContent = setup ? "Enter the one-time enrollment code from the Router host to configure your sign-in." : "Sign in to view operator status. Inference API keys are separate.";
  byId("operator-submit").textContent = setup ? "Complete setup" : "Sign in";
  password.autocomplete = setup ? "new-password" : "current-password";
  try {
    const response = await fetch("/dashboard/auth-options", { cache: "no-store" });
    if (!response.ok) throw new Error();
    const modes = await response.json();
    method.querySelector('[value="key"]').disabled = !modes.key;
    method.querySelector('[value="password"]').disabled = !modes.password;
    method.querySelector('[value="both"]').disabled = !(setup && modes.key && modes.password);
    method.querySelector('[value="both"]').hidden = !setup;
    byId("operator-method-wrap").hidden = !(modes.key && modes.password);
    byId("operator-toggle").hidden = !(modes.key && modes.password);
    method.value = modes.key ? "key" : "password";
    update();
    fields.disabled = false;
    notice.textContent = "";
  } catch {
    notice.textContent = "Could not load the sign-in options. Reload to try again.";
    return;
  }
  method.addEventListener("change", update);
  byId("operator-toggle").addEventListener("click", () => {
    method.value = method.value === "key" ? "password" : "key";
    byId("operator-toggle").textContent = method.value === "key" ? "Use username and password instead" : "Use a key instead";
    update();
  });
  const confirm = byId("operator-continue");
  const revealNotice = byId("operator-reveal-notice");
  const revealKey = byId("operator-generated-key");
  const submit = (endpoint, payload) => fetch(endpoint, {
    method: "POST", headers: { "Content-Type": "application/json" },
    body: JSON.stringify(payload), cache: "no-store", credentials: "same-origin",
  });
  confirm.addEventListener("click", async () => {
    if (!pending || confirm.disabled) return;
    confirm.disabled = true;
    revealNotice.textContent = "";
    try {
      const response = await submit("/dashboard/setup/key", pending);
      if (response.status === 429) throw new Error("Wait a moment and try again.");
      if (response.status === 409) throw new Error("Setup is already complete. Reload and try signing in with your saved key.");
      if (response.status !== 201) throw new Error("Setup was rejected. Reload and check the enrollment code and account details.");
      pending = undefined;
      revealKey.value = "";
      window.location.replace("/dashboard");
    } catch (error) {
      revealNotice.textContent = error instanceof TypeError
        ? "Could not confirm setup. Keep your saved key. Reload to check whether setup completed."
        : error.message;
      confirm.disabled = false;
    }
  });
  form.addEventListener("submit", async (event) => {
    event.preventDefault();
    if (fields.disabled) return;
    fields.disabled = true;
    notice.textContent = "";
    const useKey = method.value !== "password";
    const credentials = { username: username.value, password: password.value };
    const payload = setup
      ? useKey
        ? { code: code.value, ...(method.value === "both" ? { password_login: credentials } : {}) }
        : { code: code.value, ...credentials }
      : useKey ? { key: key.value } : credentials;
    const endpoint = `/dashboard/${setup ? "setup" : "login"}${useKey ? "/key" : ""}`;
    try {
      if (setup && useKey) {
        if (!globalThis.crypto?.subtle) throw new Error("Key setup requires a secure browser origin.");
        const bytes = crypto.getRandomValues(new Uint8Array(32));
        const generated = btoa(String.fromCharCode(...bytes)).replaceAll("+", "-").replaceAll("/", "_").replace(/=+$/, "");
        const verifier = [...new Uint8Array(await crypto.subtle.digest("SHA-256", new TextEncoder().encode(generated)))];
        pending = { ...payload, verifier };
        code.value = password.value = key.value = "";
        revealKey.value = generated;
        form.hidden = true;
        byId("operator-reveal").hidden = false;
        revealKey.focus();
      } else {
        const response = await submit(endpoint, payload);
        if (!response.ok) throw new Error(response.status === 429 ? "Wait a moment and try again." : "Sign-in or setup was rejected. Check the details and try again.");
        window.location.replace("/dashboard");
      }
    } catch (error) {
      notice.textContent = error.message || "Could not contact the operator console.";
      fields.disabled = false;
    }
  });
})();
