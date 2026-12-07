"use strict";

const byId = (id) => document.getElementById(id);
const pages = ["login", "register", "about", "recover", "verify-email", "reset-password", "dashboard", "provision"];
const signedInPage = location.pathname === "/provision" ? "provision" : "dashboard";
let page;
let refreshId = 0;
let devices = [];
let selectedDevice;
let enrollment;
let modelDraftDevice;
const cocoLabels = (
  "person|bicycle|car|motorcycle|airplane|bus|train|truck|boat|traffic light|fire hydrant|stop sign|parking meter|bench|bird|cat|dog|horse|sheep|cow|" +
  "elephant|bear|zebra|giraffe|backpack|umbrella|handbag|tie|suitcase|frisbee|skis|snowboard|sports ball|kite|baseball bat|baseball glove|" +
  "skateboard|surfboard|tennis racket|bottle|wine glass|cup|fork|knife|spoon|bowl|banana|apple|sandwich|orange|broccoli|carrot|hot dog|pizza|donut|" +
  "cake|chair|couch|potted plant|bed|dining table|toilet|tv|laptop|mouse|remote|keyboard|cell phone|microwave|oven|toaster|sink|refrigerator|" +
  "book|clock|vase|scissors|teddy bear|hair drier|toothbrush"
).split("|");
const modelForm = byId("model-form");
const diagnosticForm = byId("diagnostic-form");
const diagnosticInput = diagnosticForm.elements.command;
const diagnosticTranscripts = new Map();
let diagnosticHistoryIndex = null;
let diagnosticDraft = "";
cocoLabels.forEach((label, id) => modelForm.elements.trigger.add(new Option(label, id)));
modelForm.addEventListener("input", () => { modelDraftDevice = selectedDevice; });

class DeviceTabClosedError extends Error {}

function notify(text = "", error = false) {
  const message = byId("message");
  message.textContent = text;
  message.classList.toggle("error", error);
  message.hidden = !text;
}

function notifyActionError(error) {
  if (error instanceof DeviceTabClosedError) {
    notify();
  } else {
    notify(error.message, true);
  }
}

function show(next) {
  refreshId++;
  page = next;
  byId("loading").hidden = true;
  for (const name of pages) byId(name).hidden = name !== next;
  const signedIn = next === "dashboard" || next === "provision";
  const main = document.querySelector("main");
  main.classList.toggle("signed-in", next === "dashboard");
  main.querySelector(".logo").hidden = signedIn;
  (next === "dashboard" ? byId("device-pane") : main).append(byId("message"));
  if (!signedIn) {
    devices = [];
    diagnosticTranscripts.clear();
    clearDiagnosticInput();
    selectedDevice = enrollment = modelDraftDevice = undefined;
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
    kernel: specs.kernel,
    architecture: specs.architecture,
    cpus: Number.isSafeInteger(specs.cpus) && specs.cpus > 0 ? String(specs.cpus) : "",
    "memory-usage": usageText(specs.memoryUsedBytes, specs.memoryFreeBytes),
    "disk-usage": usageText(specs.diskUsedBytes, specs.diskFreeBytes),
  };
  for (const [field, value] of Object.entries(fields)) {
    byId("device-" + field).textContent = typeof value === "string" && value ? value : "—";
  }
  byId("device-status").dataset.online = String(device.online);
  const jobMessage = device.jobDetail || (device.jobState === "queued" ? "Waiting for the device to check in." : "");
  byId("firmware-state").textContent = device.jobType === "firmware_upload" ? jobMessage : "";
  const zipSupported = specs.firmware_upload === true;
  const firmwareForm = byId("firmware-form");
  firmwareForm.hidden = !zipSupported;
  byId("firmware-help").hidden = zipSupported;
  byId("firmware-help").textContent = "Update the device over USB to enable Cloud ZIP uploads.";
  byId("queue-firmware").disabled = firmwareForm.dataset.uploading === "true" || device.jobState === "queued";
  renderModels(device, jobMessage);
  renderDiagnostics(device);
}

function renderDiagnostics(device) {
  const supported = device.specs.diagnostic_poll === true;
  byId("diagnostic-terminal").hidden = !supported;
  diagnosticInput.disabled = !device.online;
  byId("diagnostic-status").textContent = !supported ? "Update the device firmware to use the remote shell."
    : !device.online ? "The device is offline." : "";
  if (!supported) return;

  const transcript = diagnosticTranscript(device.id);
  const prompt = `root@${device.specs.hostname || "device"}:#`;
  byId("terminal-title").textContent = `root@${device.specs.hostname || "device"}`;
  diagnosticForm.querySelector(".terminal-prompt").textContent = prompt;
  diagnosticForm.hidden = Boolean(transcript.request);

  // Rebuild the transcript only when it changes, so refreshes keep the scroll position.
  const entries = [...transcript.entries];
  if (transcript.request) entries.push({ command: transcript.request, output: "" });
  const signature = JSON.stringify([prompt, entries]);
  const output = byId("diagnostic-output");
  if (output.dataset.signature === signature) return;
  output.dataset.signature = signature;
  output.replaceChildren(...entries.flatMap(({ command, output: text }) => {
    const promptSpan = document.createElement("span");
    promptSpan.className = "terminal-prompt";
    promptSpan.textContent = prompt;
    return [promptSpan, ` ${command}\n`, text ? `${text}\n` : ""];
  }));
  const screen = byId("terminal-screen");
  screen.scrollTop = screen.scrollHeight;
}

// Clicking the screen focuses the prompt unless text is being selected.
byId("terminal-screen").addEventListener("click", () => {
  if (!window.getSelection().toString() && !diagnosticForm.hidden) diagnosticInput.focus();
});

function diagnosticTranscript(id) {
  if (!diagnosticTranscripts.has(id)) {
    diagnosticTranscripts.set(id, { entries: [], history: [], request: null });
  }
  return diagnosticTranscripts.get(id);
}

function clearDiagnosticInput() {
  diagnosticHistoryIndex = null;
  diagnosticDraft = "";
  diagnosticInput.value = "";
}

diagnosticInput.addEventListener("input", () => {
  diagnosticHistoryIndex = null;
});
diagnosticInput.addEventListener("keydown", (event) => {
  if (event.ctrlKey && event.key === "l") {
    event.preventDefault();
    diagnosticTranscript(selectedDevice).entries.length = 0;
    renderSelection();
    return;
  }
  if (event.key !== "ArrowUp" && event.key !== "ArrowDown") return;
  const history = diagnosticTranscripts.get(selectedDevice)?.history;
  if (!history?.length || (event.key === "ArrowDown" && diagnosticHistoryIndex === null)) return;
  event.preventDefault();
  if (diagnosticHistoryIndex === null) {
    diagnosticDraft = diagnosticInput.value;
    diagnosticHistoryIndex = history.length;
  }
  if (event.key === "ArrowUp") {
    diagnosticHistoryIndex = Math.max(0, diagnosticHistoryIndex - 1);
  } else {
    diagnosticHistoryIndex++;
  }
  if (diagnosticHistoryIndex >= history.length) {
    diagnosticInput.value = diagnosticDraft;
    diagnosticHistoryIndex = null;
  } else {
    diagnosticInput.value = history[diagnosticHistoryIndex];
  }
  diagnosticInput.setSelectionRange(diagnosticInput.value.length, diagnosticInput.value.length);
});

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

function renderModels(device, jobMessage) {
  const { vision } = device;
  modelForm.hidden = !vision;
  byId("queue-model").disabled = device.jobState === "queued";
  byId("model-job").textContent = device.jobType === "vision" ? jobMessage : "";
  const status = {
    disabled: "Disabled",
    waiting_for_camera: "Waiting for stereo capture",
    detecting: "Detecting objects",
    worker_failed: "Inference failed. See the device log.",
  };
  byId("model-status").textContent = vision
    ? (device.online ? status[vision.status] : "Offline. Showing last report.")
    : "No model support reported by this device.";
  if (vision && modelDraftDevice !== device.id) {
    modelForm.elements.enabled.checked = vision.settings.enabled;
    modelForm.elements.model.value = vision.settings.model ?? "nano";
    modelForm.elements.trigger.value = vision.settings.trigger_class ?? "";
  }
  const rows = (vision?.detections || []).map(item => {
    const row = document.createElement("li");
    row.textContent = `${cocoLabels[item.class_id]} · ${item.confidence / 10}%`;
    return row;
  });
  byId("model-detections").replaceChildren(...rows);
  byId("model-triggers").replaceChildren(...(device.triggers || []).map(event => {
    const row = document.createElement("li");
    row.textContent = `${dateText(event.received)} · ${cocoLabels[event.detection.class_id]} trigger`;
    return row;
  }));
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
    if (page !== signedInPage) {
      show(signedInPage);
      if (page === "dashboard") {
        const params = new URLSearchParams(location.hash.slice(1));
        selectedDevice = data.devices.find(({ id }) => String(id) === params.get("device"))?.id;
        selectDeviceTab(byId(selectedDevice !== undefined && params.get("tab") === "local"
          ? "local-tab" : "cloud-tab"));
      }
    }
    renderDevices(data);
  } catch (error) {
    if (id !== refreshId) return;
    if (error.status === 401) {
      const expired = page === "dashboard" || page === "provision";
      show(expired ? "login" : window.history.state?.authPage ?? "login");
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
      const data = Object.fromEntries(new FormData(form));
      if ("password_confirmation" in data && data.password_confirmation !== data.password) {
        throw new Error("Passwords do not match.");
      }
      await handler(data);
      form.reset();
    } catch (error) {
      notifyActionError(error);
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
      notifyActionError(error);
    } finally {
      button.disabled = false;
    }
  });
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
diagnosticForm.addEventListener("submit", async (event) => {
  event.preventDefault();
  const device = devices.find((item) => item.id === selectedDevice);
  if (!device?.online || device.specs.diagnostic_poll !== true) return;
  const transcript = diagnosticTranscript(device.id);
  if (transcript.request) {
    notify("A command is already running.", true);
    return;
  }
  const command = diagnosticInput.value.trim();
  if (!command) return;
  notify();
  transcript.request = command;
  if (transcript.history.at(-1) !== command) transcript.history.push(command);
  if (transcript.history.length > 200) transcript.history.shift();
  clearDiagnosticInput();
  renderDiagnostics(device);
  let output;
  try {
    const result = await request("/api/device/diagnostic", { id: device.id, command });
    output = result.output.trimEnd();
  } catch (error) {
    output = error.message;
  }
  transcript.entries.push({ command, output });
  if (transcript.entries.length > 200) transcript.entries.shift();
  transcript.request = null;
  if (selectedDevice === device.id) {
    renderSelection();
    diagnosticInput.focus();
  }
});
modelForm.addEventListener("submit", async (event) => {
  event.preventDefault();
  const id = selectedDevice;
  const trigger = modelForm.elements.trigger.value;
  const settings = {
    enabled: modelForm.elements.enabled.checked,
    model: modelForm.elements.model.value,
    trigger_class: trigger === "" ? null : Number(trigger),
  };
  byId("queue-model").disabled = true;
  try {
    await request("/api/device/vision", { id, settings });
    modelDraftDevice = undefined;
    await refresh();
  } catch (error) {
    byId("queue-model").disabled = false;
    notify(error.message, true);
  }
});

onClick("sign-out", async () => {
  await request("/api/logout", {});
  show("login");
});
function handoffToDevice(path, action, load, prompt) {
  const usbOrigin = "http://192.168.77.1:8080";
  const url = new URL(path, usbOrigin);
  url.hash = new URLSearchParams({ dashboard: location.origin });
  const tab = window.open(url, "_blank");
  if (!tab) throw new Error("Allow pop-ups for this dashboard and try again.");
  notify("Connecting to the device over USB…");

  return new Promise((resolve, reject) => {
    let payload;
    const connectionTimeout = setTimeout(() => {
      finish(new Error("The device setup tab did not respond. Check the USB connection and firmware version."));
    }, 15000);
    const closeCheck = setInterval(() => {
      if (tab.closed) finish(new DeviceTabClosedError());
    }, 500);

    function finish(error) {
      clearTimeout(connectionTimeout);
      clearInterval(closeCheck);
      window.removeEventListener("message", receive);
      if (error) reject(error);
      else resolve();
    }

    async function receive(event) {
      if (event.origin !== usbOrigin || event.source !== tab) return;
      if (event.data === `c2kit:${action}:ready`) {
        clearTimeout(connectionTimeout);
        try {
          payload ??= load();
          const data = await payload;
          if (tab.closed) return;
          tab.postMessage({ type: `c2kit:${action}:payload`, data }, usbOrigin);
          notify(prompt);
        } catch (error) {
          finish(error);
        }
      } else if (payload && event.data === `c2kit:${action}:complete`) {
        finish();
        if (action === "setup") tab.close();
      }
    }

    window.addEventListener("message", receive);
  });
}

async function provisionOverUsb(payload) {
  await handoffToDevice("/setup", "setup", async () => {
    const { id, bundle } = await request("/api/provision", payload);
    if (page === "dashboard" && selectedDevice === id) {
      enrollment = { id, key: bundle.device_key };
    }
    return bundle;
  },
    "Finish linking in the device tab.");
  if (enrollment && enrollment.id === payload.id) enrollment = undefined;
  notify("Device linked. It will check in when it has internet access.");
}

onClick("link-usb-device", () => provisionOverUsb({}));
onClick("provision-selected-device", () => {
  const id = selectedDevice;
  const device = devices.find((device) => device.id === id);
  const key = !device.lastSeen && enrollment?.id === id ? enrollment.key : "";
  if (!key && !window.confirm("Provisioning this device will replace its existing key. Continue?")) return;
  return provisionOverUsb({ id, device_key: key || undefined });
});
onSubmit("usb-update-form", async ({ image }) => {
  if (!/\.zip$/i.test(image.name)) throw new Error("Choose a firmware ZIP.");
  await handoffToDevice("/", "update", () => image, "Confirm the update in the device tab.");
  notify("The device accepted the update and is rebooting.");
});
byId("device-list").addEventListener("click", async (event) => {
  const button = event.target.closest("button");
  if (!button) return;
  const id = Number(button.closest(".device-row").dataset.id);
  if (button.classList.contains("select-device")) {
    if (selectedDevice !== id) {
      modelDraftDevice = undefined;
      clearDiagnosticInput();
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
  clearDiagnosticInput();
  selectedDevice = data.id;
  enrollment = { id: data.id, key: data.key };
  selectDeviceTab(byId("local-tab"));
  await refresh();
});

setInterval(() => { if (page === "dashboard") refresh(); }, 5000);
