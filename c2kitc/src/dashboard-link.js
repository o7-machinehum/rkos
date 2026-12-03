"use strict";

function connectDashboard(action, receive) {
  const opener = window.opener;
  const origin = new URLSearchParams(location.hash.slice(1)).get("dashboard");
  if (!opener || !origin) return;

  let dashboard;
  try {
    dashboard = new URL(origin);
  } catch {
    return;
  }
  if (dashboard.origin !== origin ||
      (dashboard.protocol !== "https:" &&
       !(dashboard.protocol === "http:" && dashboard.hostname === "127.0.0.1"))) return;

  window.addEventListener("message", (event) => {
    if (event.source === opener && event.origin === origin &&
        event.data?.type === `c2kit:${action}:payload`) {
      receive(event.data.data, origin);
    }
  });
  opener.postMessage(`c2kit:${action}:ready`, origin);
  return () => opener.postMessage(`c2kit:${action}:complete`, origin);
}
