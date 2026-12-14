export class DeviceTabClosedError extends Error {}

export function handoffToDevice(notify, path, action, load, prompt) {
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
