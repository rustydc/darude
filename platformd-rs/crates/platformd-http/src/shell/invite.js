// Keep the destination when switching from creating an account to signing in.
const form = document.getElementById("form");
const error = document.getElementById("err");
const submit = form.querySelector("button");
const params = new URLSearchParams(location.search);
const signup = form.getAttribute("action") === "/signup";
const token = params.get("token");
const next = params.get("next");
if (signup) {
  if (token) {
    const invitation = "/shared/" + encodeURIComponent(token);
    document.getElementById("sign-in").href = "/login?next=" + encodeURIComponent(invitation);
  } else {
    error.textContent = "Open your invitation link to create an account.";
    submit.disabled = true;
  }
} else if (next && /^\/shared\/[A-Za-z0-9_-]+$/.test(next)) {
  document.getElementById("intro").hidden = false;
}

form.addEventListener("submit", async event => {
  event.preventDefault();
  if (submit.disabled) return;
  error.textContent = "";
  submit.disabled = true;
  try {
    const body = Object.fromEntries(new FormData(form));
    const response = await fetch(form.action, {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ ...body, ...(signup ? { token } : { next }) }),
    });
    const result = await response.json();
    if (response.ok) {
      location.replace(result.routeUrl || result.next || "/shell/");
      return;
    }
    error.textContent = result.error || "Couldn’t continue. Please try again.";
  } catch {
    error.textContent = "Couldn’t reach Darude. Check your connection and try again.";
  }
  submit.disabled = false;
});
