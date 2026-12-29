"use strict";

const token = location.hash.slice(1);
const form = document.getElementById("account");
const submit = form.querySelector("button");
const title = document.getElementById("title");
const note = document.getElementById("status");
const error = document.getElementById("err");
const signOut = document.getElementById("sign-out");
const home = document.getElementById("home");

function unavailable(message) {
  title.textContent = "Invitation unavailable";
  note.textContent = message;
  form.hidden = signOut.hidden = true;
  form.reset();
  home.textContent = "Go to Darude";
}

async function send(path, data) {
  error.textContent = "";
  try {
    const response = await fetch(path, {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify(data),
    });
    const result = await response.json();
    if (response.ok) return result;
    if (response.status === 410) unavailable(result.error);
    else error.textContent = result.error || "Please try again.";
  } catch {
    error.textContent = "Couldn’t reach Darude. Check your connection and try again.";
  }
}

async function check() {
  if (!/^[A-Za-z0-9_-]{43}$/.test(token)) {
    unavailable("Open the complete link from your admin, including the part after #.");
    return;
  }
  const result = await send(location.pathname + "/check", { token });
  if (!result) {
    if (error.textContent) note.textContent = "Reload to check the invitation again.";
    return;
  }
  if (result.signedInAs) {
    title.textContent = "Invitation for @" + result.handle;
    note.textContent = "You’re signed in as @" + result.signedInAs +
      ". Open this link in a private window, or sign out to create the new account.";
    signOut.hidden = false;
    home.textContent = "Keep using @" + result.signedInAs;
    return;
  }
  note.textContent = "Your username is reserved. Choose a display name and password to join " + location.host + ".";
  document.getElementById("handle").value = result.handle;
  form.hidden = false;
}

signOut.addEventListener("click", async () => {
  signOut.disabled = true;
  if (await send("/logout", {})) location.reload();
  else signOut.disabled = false;
});

form.addEventListener("submit", async event => {
  event.preventDefault();
  if (submit.disabled || form.hidden) return;
  const { displayName, password } = form.elements;
  submit.disabled = true;
  if (await send(location.pathname, { token, displayName: displayName.value, password: password.value })) {
    location.replace("/shell/");
    return;
  }
  submit.disabled = false;
});

// Opening another link for the same username can be a fragment-only navigation.
window.addEventListener("hashchange", () => location.reload());
check();
