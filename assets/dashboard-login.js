(() => {
  "use strict";
  const byId = (id) => document.getElementById(id);
  const setup = document.body.hasAttribute("data-first-run");
  const fields = byId("operator-fields");
  const username = byId("username");
  const password = byId("password");
  const code = byId("setup-code");
  const notice = byId("operator-notice");

  if (setup) {
    byId("operator-heading").textContent = "Create the operator account";
    byId("operator-description").textContent = "Choose a username (3–64 letters, numbers, dots, underscores, or hyphens) and a password of at least 12 characters.";
    byId("operator-submit").textContent = "Create account";
    byId("setup-fields").hidden = false;
    code.disabled = false;
    code.required = true;
    username.minLength = 3;
    username.pattern = "[A-Za-z0-9._\\-]+";
    password.autocomplete = "new-password";
    password.minLength = 12;
  }
  fields.disabled = false;
  notice.textContent = "";

  byId("operator-form").addEventListener("submit", async (event) => {
    event.preventDefault();
    fields.disabled = true;
    notice.textContent = setup ? "Creating account…" : "Signing in…";
    const data = { username: username.value, password: password.value };
    if (setup) data.code = code.value.trim();
    password.value = "";
    code.value = "";
    try {
      const response = await fetch(setup ? "/dashboard/setup" : "/dashboard/login", {
        method: "POST", credentials: "same-origin", cache: "no-store", redirect: "error",
        headers: { "Content-Type": "application/json" }, body: JSON.stringify(data),
      });
      if (response.status === 204 || (setup && response.status === 409)) {
        window.location.replace("/dashboard");
        return;
      }
      notice.textContent = response.status === 401 ? "Check your details and try again."
        : response.status === 429 ? "Wait a moment and try again."
        : "Operator access is unavailable. Try again.";
    } catch {
      notice.textContent = "Could not reach the operator console.";
    }
    fields.disabled = false;
    (setup ? code : password).focus();
  });
})();
