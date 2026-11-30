"use strict";

const byId = (id) => document.getElementById(id);
const pages = ["login", "register", "about", "recover", "recovery-key", "dashboard"];
let page;
let refreshId = 0;
let keyIssued = false;
let recoveryNext;

function notify(text = "", error = false) {
  const message = byId("message");
  message.textContent = text;
  message.classList.toggle("error", error);
  message.hidden = !text;
}

function show(next) {
  refreshId++;
  page = next;
  byId("loading").hidden = true;
  for (const name of pages) byId(name).hidden = name !== next;
  byId("account").hidden = next !== "dashboard";
  if (next !== "recovery-key") byId("recovery-key-value").value = "";
  if (next !== "dashboard") {
    byId("enrollment").hidden = true;
    byId("enrollment-key").value = "";
  }
  notify();
}

async function request(path, payload) {
  const options = payload === undefined ? {} : {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify(payload),
  };
  const response = await fetch(path, options);
  const content = response.status === 204 ? null : await response.json();
  if (!response.ok) {
    const failure = new Error(content?.error || "The request failed.");
    failure.status = response.status;
    throw failure;
  }
  return content;
}

function renderDevice(data) {
  const { device } = data;
  keyIssued = data.keyIssued;
  byId("account-username").textContent = data.username;
  byId("device-key").textContent = keyIssued ? "Replace device key" : "Create device key";
  byId("device-host").textContent = device ? "Enrolled device" : "No device connected";
  byId("device-status").textContent = device ? (device.online ? "Online" : "Offline") : "";
  byId("device-status").dataset.online = String(device?.online === true);
  byId("device-detail").textContent = device
    ? "Last seen " + new Date(device.lastSeen * 1000).toLocaleString()
    : keyIssued
      ? "Waiting for c2kitc to connect."
      : "Create a key to connect your device.";
}

async function refresh() {
  const id = ++refreshId;
  try {
    const data = await request("/api/device");
    if (id !== refreshId) return;
    if (page !== "dashboard") show("dashboard");
    renderDevice(data);
  } catch (error) {
    if (id !== refreshId) return;
    if (error.status === 401) {
      const expired = page === "dashboard";
      show("login");
      if (expired) notify("Your session expired. Sign in again.");
    } else {
      if (!page) show("login");
      notify("Could not reach c2kitd. Try again shortly.", true);
    }
  }
}

function onSubmit(formId, handler) {
  byId(formId).addEventListener("submit", async (event) => {
    event.preventDefault();
    notify();
    const form = event.currentTarget;
    const submit = form.querySelector("button");
    submit.disabled = true;
    try {
      await handler(Object.fromEntries(new FormData(form)));
      form.reset();
    } catch (error) {
      notify(error.message, true);
    } finally {
      submit.disabled = false;
    }
  });
}

function onClick(id, handler) {
  byId(id).addEventListener("click", async (event) => {
    notify();
    const button = event.currentTarget;
    button.disabled = true;
    try {
      await handler();
    } catch (error) {
      notify(error.message, true);
    } finally {
      button.disabled = false;
    }
  });
}

function showRecoveryKey(key, next) {
  show("recovery-key");
  byId("recovery-key-value").value = key;
  recoveryNext = next;
}

refresh();

byId("show-register").addEventListener("click", () => show("register"));
byId("show-login").addEventListener("click", () => show("login"));
byId("show-about").addEventListener("click", () => show("about"));
byId("close-about").addEventListener("click", () => show("login"));
byId("show-recover").addEventListener("click", () => show("recover"));
byId("cancel-recover").addEventListener("click", () => show("login"));
onClick("continue-recovery", async () => {
  if (recoveryNext === "dashboard") await refresh();
  else show("login");
});

onSubmit("login-form", async (data) => {
  const result = await request("/api/login", data);
  if (result?.recoveryKey) showRecoveryKey(result.recoveryKey, "dashboard");
  else await refresh();
});
onSubmit("register-form", async (data) => {
  await request("/api/register", data);
  show("login");
  byId("login-form").elements.username.value = data.username;
  notify("Account created. You can now sign in.");
});
onSubmit("recover-form", async (data) => {
  const result = await request("/api/recover", data);
  byId("login-form").elements.username.value = data.username;
  showRecoveryKey(result.recoveryKey, "login");
});

onClick("sign-out", async () => {
  await request("/api/logout", {});
  show("login");
});
onClick("device-key", async () => {
  if (keyIssued && !window.confirm("Replace the device key? The current device will be disconnected.")) return;
  const data = await request("/api/device/key", {});
  if (page !== "dashboard") return;
  byId("enrollment-key").value = data.key;
  byId("enrollment").hidden = false;
  await refresh();
});

async function copy(input, label) {
  try {
    await navigator.clipboard.writeText(input.value);
    notify(label + " copied.");
  } catch {
    input.focus();
    input.select();
    notify("Press Ctrl+C to copy.");
  }
}

onClick("copy-key", () => copy(byId("enrollment-key"), "Device key"));
onClick("copy-recovery-key", () => copy(byId("recovery-key-value"), "Recovery key"));
setInterval(() => { if (page === "dashboard") refresh(); }, 5000);
