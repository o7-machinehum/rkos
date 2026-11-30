"use strict";

const byId = (id) => document.getElementById(id);
const pages = ["login", "register", "about", "recover", "recovery-key", "dashboard"];
let page;
let refreshId = 0;
let devices = [];
let selectedDevice;
let enrollmentDevice;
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
  const signedIn = next === "dashboard";
  const main = document.querySelector("main");
  main.classList.toggle("signed-in", signedIn);
  main.querySelector(".logo").hidden = signedIn;
  (signedIn ? byId("device-pane") : main).append(byId("message"));
  if (next !== "recovery-key") byId("recovery-key-value").value = "";
  if (!signedIn) {
    devices = [];
    selectedDevice = enrollmentDevice = undefined;
    byId("device-list").replaceChildren();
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

function deviceName(device) {
  const hostname = typeof device.specs.hostname === "string" ? device.specs.hostname : "";
  if (device.name && hostname) return device.name + " [" + hostname + "]";
  return device.name || hostname || "Device " + device.id;
}

const dateText = (seconds) => seconds ? new Date(seconds * 1000).toLocaleString() : "—";

function renderSelection() {
  for (const button of byId("device-list").querySelectorAll(".select-device")) {
    button.setAttribute("aria-pressed", Number(button.dataset.id) === selectedDevice);
  }
  const device = devices.find(({ id }) => id === selectedDevice);
  byId("device-empty").hidden = Boolean(device);
  byId("device-empty").textContent = devices.length ? "Select a device." : "Add a device to get started.";
  byId("device-info").hidden = !device;
  byId("enrollment").hidden = !device || enrollmentDevice !== device.id;
  if (!device) return;

  const { specs } = device;
  const fields = {
    host: deviceName(device),
    status: device.online ? "Online" : device.lastSeen ? "Offline" : "Waiting for check-in",
    connected: dateText(device.connectedAt),
    "last-seen": dateText(device.lastSeen),
    address: device.address,
    system: specs.system,
    kernel: specs.kernel,
    architecture: specs.architecture,
    cpus: Number.isSafeInteger(specs.cpus) && specs.cpus > 0 ? String(specs.cpus) : "",
    memory: Number.isFinite(specs.memoryBytes) && specs.memoryBytes > 0
      ? (specs.memoryBytes / 1024 ** 3).toLocaleString(undefined, { maximumFractionDigits: 1 }) + " GiB"
      : "",
  };
  for (const [field, value] of Object.entries(fields)) {
    byId("device-" + field).textContent = typeof value === "string" && value ? value : "—";
  }
  byId("device-status").dataset.online = String(device.online);
}

function renderDevices(data) {
  devices = data.devices;
  byId("account-username").textContent = data.username;
  const list = byId("device-list");
  for (const [index, device] of devices.entries()) {
    if (!list.children[index]) list.append(byId("device-row").content.cloneNode(true));
    const row = list.children[index];
    row.dataset.id = device.id;
    const button = row.querySelector(".select-device");
    button.dataset.id = device.id;
    const name = deviceName(device);
    if (button.textContent !== name) button.textContent = name;
    const trash = row.querySelector(".delete-device");
    trash.title = "Delete " + name;
    trash.setAttribute("aria-label", trash.title);
  }
  while (list.children.length > devices.length) list.lastElementChild.remove();
  if (!devices.some(({ id }) => id === enrollmentDevice)) {
    enrollmentDevice = undefined;
    byId("enrollment-key").value = "";
  }
  if (!devices.some(({ id }) => id === selectedDevice)) selectedDevice = undefined;
  renderSelection();
}

async function refresh() {
  const id = ++refreshId;
  try {
    const data = await request("/api/device");
    if (id !== refreshId) return;
    if (page !== "dashboard") show("dashboard");
    renderDevices(data);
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
byId("device-list").addEventListener("click", async (event) => {
  const button = event.target.closest("button");
  if (!button) return;
  const id = Number(button.closest(".device-row").dataset.id);
  if (button.classList.contains("select-device")) {
    selectedDevice = id;
    renderSelection();
    return;
  }

  const device = devices.find((device) => device.id === id);
  if (!window.confirm("Delete " + deviceName(device) + " and revoke its device key?")) return;
  try {
    await request("/api/device/delete", { id });
    if (page === "dashboard") await refresh();
  } catch (error) {
    notify(error.message, true);
  }
});

onClick("rename-device", async () => {
  const device = devices.find(({ id }) => id === selectedDevice);
  const name = window.prompt("Device name (leave blank to use the hostname)", device.name || "");
  if (name === null) return;
  await request("/api/device/rename", { id: device.id, name: name.trim() });
  if (page === "dashboard") await refresh();
});

async function issueDeviceKey(payload) {
  const data = await request("/api/device/key", payload);
  if (page !== "dashboard") return;
  selectedDevice = enrollmentDevice = data.id;
  byId("enrollment-key").value = data.key;
  await refresh();
}

onClick("add-device", () => issueDeviceKey({}));
onClick("replace-key", async () => {
  if (!window.confirm("Replace this device’s key? The device will need the new key to reconnect.")) return;
  await issueDeviceKey({ id: selectedDevice });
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
