import { createTerminal } from "./terminal.js";
import { DeviceTabClosedError, handoffToDevice } from "./usb.js";

const byId = (id) => document.getElementById(id);
const pages = ["login", "register", "about", "recover", "verify-email", "reset-password", "dashboard"];
let page;
let refreshId = 0;
let devices = [];
let selectedDevice;
let enrollment;
const terminal = createTerminal(request, notify);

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
  if (!signedIn) {
    devices = [];
    terminal.reset();
    selectedDevice = enrollment = undefined;
    byId("device-list").replaceChildren();
  }
  notify();
  if (next === "register") loadRegistrationTerms(refreshId);
}

async function loadRegistrationTerms(id) {
  const form = byId("register-form");
  const panel = byId("registration-terms");
  const submit = form.querySelector("button");
  submit.disabled = panel.hidden = panel.disabled = true;
  form.elements.accepted.checked = form.elements.lawful_use.checked = false;
  try {
    const terms = await request("/api/terms");
    if (id !== refreshId) return;
    if (terms) {
      form.elements.terms_version.value = terms.version;
      byId("terms-document").textContent = terms.text;
      panel.hidden = panel.disabled = false;
    }
    submit.disabled = false;
  } catch (error) {
    if (id === refreshId) notify(error.message, true);
  }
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

function usageText(used, free) {
  if (![used, free].every((bytes) => Number.isFinite(bytes) && bytes >= 0)) return "";
  const inGiB = Math.max(used, free) >= 1024 ** 3;
  const unit = inGiB ? "GiB" : "MiB";
  const scale = inGiB ? 1024 ** 3 : 1024 ** 2;
  const format = (bytes) => (bytes / scale).toLocaleString(undefined, { maximumFractionDigits: 1 });
  return `${format(used)} / ${format(free)} ${unit}`;
}

function renderSelection() {
  for (const button of byId("device-list").querySelectorAll(".select-device")) {
    button.setAttribute("aria-pressed", Number(button.dataset.id) === selectedDevice);
  }
  const device = devices.find(({ id }) => id === selectedDevice);
  byId("device-empty").hidden = Boolean(device);
  byId("device-empty").textContent = devices.length ? "Select a device." : "Add a device to get started.";
  byId("device-info").hidden = !device;
  terminal.show(device);
  if (!device) return;

  const hasCheckedIn = Boolean(device.lastSeen);
  byId("provision-note").hidden = hasCheckedIn;
  for (const section of byId("cloud-panel").querySelectorAll("[data-requires-online]")) {
    section.hidden = !device.online;
  }
  const { specs } = device;
  const fields = {
    host: deviceName(device),
    status: device.online ? "Online" : device.lastSeen ? "Offline" : "Waiting for check-in",
    "last-seen": dateText(device.lastSeen),
    "local-address": specs.localIp,
    "global-address": device.address,
    system: specs.system,
    "hardware-model": specs.hardwareModel,
    "hardware-id": specs.hardwareId,
    "os-version": specs.osVersion,
    "c2kit-version": specs.c2kitVersion,
    "memory-usage": usageText(specs.memoryUsedBytes, specs.memoryFreeBytes),
    "disk-usage": usageText(specs.diskUsedBytes, specs.diskFreeBytes),
  };
  for (const [field, value] of Object.entries(fields)) {
    byId("device-" + field).textContent = typeof value === "string" && value ? value : "—";
  }
  byId("device-status").dataset.online = String(device.online);
  const queued = device.firmwareState === "queued";
  byId("firmware-state").textContent = device.firmwareDetail || (queued ? "Waiting for the device to check in." : "");
  const zipSupported = specs.firmware_upload === true;
  const firmwareForm = byId("firmware-form");
  firmwareForm.hidden = !zipSupported;
  byId("firmware-help").hidden = zipSupported;
  byId("firmware-help").textContent = "Update the device over USB to enable Cloud ZIP uploads.";
  byId("queue-firmware").disabled = firmwareForm.dataset.uploading === "true" || queued;
}

const deviceTabs = [...byId("device-tabs").querySelectorAll('[role="tab"]')];

function selectDeviceTab(activeTab) {
  for (const tab of deviceTabs) {
    const active = tab === activeTab;
    tab.setAttribute("aria-selected", String(active));
    tab.tabIndex = active ? 0 : -1;
    byId(tab.getAttribute("aria-controls")).hidden = !active;
  }
  const url = new URL(location.href);
  url.hash = selectedDevice === undefined ? "" : new URLSearchParams({
    device: selectedDevice,
    tab: activeTab.id === "local-tab" ? "local" : "cloud",
  });
  if (url.href !== location.href) window.history.replaceState(null, "", url);
}

for (const tab of deviceTabs) {
  tab.addEventListener("click", () => selectDeviceTab(tab));
  tab.addEventListener("keydown", (event) => {
    let next;
    switch (event.key) {
      case "Home": next = deviceTabs[0]; break;
      case "End": next = deviceTabs[1]; break;
      case "ArrowLeft":
      case "ArrowRight": next = deviceTabs.find((other) => other !== tab); break;
      default: return;
    }
    event.preventDefault();
    selectDeviceTab(next);
    next.focus();
  });
}

function renderDevices(data) {
  devices = data.devices;
  byId("account-email").textContent = data.email;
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
  if (enrollment && !devices.some(({ id }) => id === enrollment.id)) enrollment = undefined;
  if (selectedDevice !== undefined && !devices.some(({ id }) => id === selectedDevice)) {
    selectedDevice = undefined;
    selectDeviceTab(byId("cloud-tab"));
  }
  renderSelection();
}

async function refresh() {
  const id = ++refreshId;
  try {
    const data = await request("/api/device");
    if (id !== refreshId) return;
    if (page !== "dashboard") {
      show("dashboard");
      const params = new URLSearchParams(location.hash.slice(1));
      selectedDevice = data.devices.find(({ id }) => String(id) === params.get("device"))?.id;
      selectDeviceTab(byId(selectedDevice !== undefined && params.get("tab") === "local"
        ? "local-tab" : "cloud-tab"));
    }
    renderDevices(data);
  } catch (error) {
    if (id !== refreshId) return;
    if (error.status === 401) {
      const expired = page === "dashboard";
      show(expired ? "login" : window.history.state?.authPage ?? "login");
      if (expired) notify("Your session expired. Sign in again.");
    } else {
      if (!page) show("login");
      notify("Could not reach c2kitd. Try again shortly.", true);
    }
  }
}

async function runAction(button, handler) {
  notify();
  button.disabled = true;
  try {
    await handler();
  } catch (error) {
    if (error instanceof DeviceTabClosedError) notify();
    else notify(error.message, true);
  } finally {
    button.disabled = false;
  }
}

function onSubmit(formId, handler) {
  const form = byId(formId);
  form.addEventListener("submit", (event) => {
    event.preventDefault();
    runAction(form.querySelector("button"), async () => {
      const data = Object.fromEntries(new FormData(form));
      if ("password_confirmation" in data && data.password_confirmation !== data.password) {
        throw new Error("Passwords do not match.");
      }
      await handler(data);
      form.reset();
    });
  });
}

function onClick(id, handler) {
  const button = byId(id);
  button.addEventListener("click", () => runAction(button, handler));
}

const emailLink = new URLSearchParams(location.hash.slice(1));
function clearEmailLink() {
  const url = new URL(location.href);
  url.hash = "";
  window.history.replaceState(null, "", url);
}

if (emailLink.has("verify-email")) show("verify-email");
else if (emailLink.has("reset-password")) show("reset-password");
else refresh();

function openAuthPage(next) {
  window.history.pushState({ authPage: next }, "");
  show(next);
}

byId("show-register").addEventListener("click", () => openAuthPage("register"));
byId("show-about").addEventListener("click", () => openAuthPage("about"));
byId("show-recover").addEventListener("click", () => openAuthPage("recover"));
document.querySelector(".logo").addEventListener("click", (event) => {
  if (event.altKey || event.ctrlKey || event.metaKey || event.shiftKey) return;
  if (window.history.state?.authPage) {
    event.preventDefault();
    window.history.back();
  } else if (page === "verify-email" || page === "reset-password") {
    event.preventDefault();
    clearEmailLink();
    show("login");
  }
});
window.addEventListener("popstate", ({ state }) => {
  if (["login", "register", "about", "recover"].includes(page)) {
    show(state?.authPage ?? "login");
  }
});

onClick("confirm-email", async () => {
  await request("/api/verify-email", { token: emailLink.get("verify-email") });
  clearEmailLink();
  await refresh();
  notify("Email verified.");
});
onSubmit("login-form", async (data) => {
  const result = await request("/api/login", data);
  if (result?.verificationRequired) {
    notify("Check your email for a verification link, then sign in again.");
  } else {
    await refresh();
  }
});
onSubmit("register-form", async (data) => {
  await request("/api/register", {
    ...data,
    accepted: data.accepted === "yes",
    lawful_use: data.lawful_use === "yes",
  });
  window.history.replaceState(null, "");
  show("login");
  byId("login-form").elements.email.value = data.email;
  notify("If this is a new account, check your email for a verification link.");
});
onSubmit("recover-form", async (data) => {
  await request("/api/request-reset", data);
  notify("If that address is verified on an account, we’ll send a password reset link.");
});
onSubmit("reset-form", async (data) => {
  await request("/api/reset-password", { ...data, token: emailLink.get("reset-password") });
  clearEmailLink();
  show("login");
  notify("Password reset. You can now sign in.");
});
onSubmit("firmware-form", async ({ image }) => {
  if (!/\.zip$/i.test(image.name)) throw new Error("Choose a firmware ZIP.");
  const id = selectedDevice;
  const form = byId("firmware-form");
  form.dataset.uploading = "true";
  try {
    const response = await fetch(`/api/device/firmware/${id}`, {
      method: "POST",
      headers: { "Content-Type": "application/zip" },
      body: image,
    });
    if (!response.ok) {
      const error = await response.json().catch(() => ({}));
      throw new Error(error.error || "Firmware upload failed.");
    }
    await refresh();
    if (selectedDevice === id) notify("Firmware uploaded. Waiting for the device.");
  } finally {
    delete form.dataset.uploading;
  }
});
onClick("sign-out", async () => {
  await request("/api/logout", {});
  show("login");
});
onClick("provision-selected-device", async () => {
  const id = selectedDevice;
  const device = devices.find((device) => device.id === id);
  const key = !device.lastSeen && enrollment?.id === id ? enrollment.key : undefined;
  if (!key && !window.confirm("Provisioning this device will replace its existing key. Continue?")) return;

  await handoffToDevice(notify, "/setup", "setup", async () => {
    const bundle = await request("/api/provision", { id, device_key: key });
    // Keep the issued key for a retry if the user closes the USB tab.
    if (selectedDevice === id) enrollment = { id, key: bundle.device_key };
    return bundle;
  }, "Finish linking in the device tab.");
  if (enrollment?.id === id) enrollment = undefined;
  notify("Device linked. It will check in when it has internet access.");
});
onSubmit("usb-update-form", async ({ image }) => {
  if (!/\.zip$/i.test(image.name)) throw new Error("Choose a firmware ZIP.");
  await handoffToDevice(notify, "/", "update", () => image, "Confirm the update in the device tab.");
  notify("The device accepted the update and is rebooting.");
});
byId("device-list").addEventListener("click", async (event) => {
  const button = event.target.closest("button");
  if (!button) return;
  const id = Number(button.closest(".device-row").dataset.id);
  if (button.classList.contains("select-device")) {
    if (selectedDevice !== id) {
      selectedDevice = id;
      selectDeviceTab(byId("cloud-tab"));
    }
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

onClick("add-device", async () => {
  const data = await request("/api/device/key", {});
  if (page !== "dashboard") return;
  selectedDevice = data.id;
  enrollment = { id: data.id, key: data.key };
  selectDeviceTab(byId("local-tab"));
  await refresh();
});

setInterval(() => { if (page === "dashboard") refresh(); }, 5000);
