const byId = (id) => document.getElementById(id);

export function createTerminal(request, notify) {
  const form = byId("diagnostic-form");
  const input = form.elements.command;
  const transcripts = new Map();
  let historyIndex = null;
  let draft = "";

  let device;
  function show(next) {
    const changed = device?.id !== next?.id || device?.specs.hostname !== next?.specs.hostname;
    device = next;
    if (changed) clearDiagnosticInput();
    if (!device) return;
    const wasHidden = byId("diagnostic-terminal").hidden;
    const supported = device.specs.diagnostic_poll === true;
    byId("diagnostic-terminal").hidden = !supported;
    input.disabled = !device.online;
    byId("diagnostic-status").textContent = !supported ? "Update the device firmware to use the remote shell."
      : !device.online ? "The device is offline." : "";
    if (supported && (changed || wasHidden)) render();
  }

  function render() {
    const transcript = transcriptFor(device.id);
    const prompt = `root@${device.specs.hostname || "device"}:#`;
    byId("terminal-title").textContent = `root@${device.specs.hostname || "device"}`;
    form.querySelector(".terminal-prompt").textContent = prompt;
    form.hidden = Boolean(transcript.request);

    // Polling only updates status, so the transcript keeps its scroll position.
    const entries = [...transcript.entries];
    if (transcript.request) entries.push({ command: transcript.request, output: "" });
    byId("diagnostic-output").replaceChildren(...entries.flatMap(({ command, output: text }) => {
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
    if (!window.getSelection().toString() && !form.hidden) input.focus();
  });

  function transcriptFor(id) {
    if (!transcripts.has(id)) {
      transcripts.set(id, { entries: [], history: [], request: null });
    }
    return transcripts.get(id);
  }

  function clearDiagnosticInput() {
    historyIndex = null;
    draft = "";
    input.value = "";
  }

  input.addEventListener("input", () => {
    historyIndex = null;
  });
  input.addEventListener("keydown", (event) => {
    if (event.ctrlKey && event.key === "l") {
      event.preventDefault();
      transcriptFor(device.id).entries.length = 0;
      render();
      return;
    }
    if (event.key !== "ArrowUp" && event.key !== "ArrowDown") return;
    const history = transcripts.get(device.id)?.history;
    if (!history?.length || (event.key === "ArrowDown" && historyIndex === null)) return;
    event.preventDefault();
    if (historyIndex === null) {
      draft = input.value;
      historyIndex = history.length;
    }
    if (event.key === "ArrowUp") {
      historyIndex = Math.max(0, historyIndex - 1);
    } else {
      historyIndex++;
    }
    if (historyIndex >= history.length) {
      input.value = draft;
      historyIndex = null;
    } else {
      input.value = history[historyIndex];
    }
    input.setSelectionRange(input.value.length, input.value.length);
  });

  form.addEventListener("submit", async (event) => {
    event.preventDefault();
    if (!device?.online || device.specs.diagnostic_poll !== true) return;
    const transcript = transcriptFor(device.id);
    if (transcript.request) {
      notify("A command is already running.", true);
      return;
    }
    const command = input.value.trim();
    if (!command) return;
    notify();
    transcript.request = command;
    if (transcript.history.at(-1) !== command) transcript.history.push(command);
    if (transcript.history.length > 200) transcript.history.shift();
    clearDiagnosticInput();
    render();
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
    if (device && transcripts.get(device.id) === transcript) {
      render();
      input.focus();
    }
  });

  function reset() {
    show(undefined);
    transcripts.clear();
    byId("diagnostic-output").replaceChildren();
  }

  return { show, reset };
}
