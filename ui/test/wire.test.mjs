// Wire test for the FreeOrbit console UI (luna.mbt compiled to one ES module).
//
// jsdom has no real network stack, so `fetch` is stubbed with the exact JSON shapes
// `console/src/api.rs` returns. The test then drives the page the way a person does:
// paste a token, connect, pick a session, type a message, ask for a stop, and finally
// find out what a 401 does. Run it after the UI is built:
//
//   cd ui && moon build --target js --release
//   cp _build/js/release/build/src/src.js dist/app.js
//   cp site/index.html dist/index.html
//   node ui/test/wire.test.mjs        # from the repository root
//
// If `jsdom` is not installed next to this repository, a copy in /tmp/domtest is used.

import { createRequire } from "node:module";
import { pathToFileURL } from "node:url";
import fs from "node:fs";
import path from "node:path";

const here = import.meta.dirname; // ui/test
const uiDir = path.resolve(here, "..");
const distDir = path.join(uiDir, "dist");

const require = createRequire(import.meta.url);

function loadJsdom() {
  const candidates = [
    null, // normal resolution from this directory / its parents
    "/tmp/domtest/node_modules",
    path.join(uiDir, "node_modules"),
    path.join(here, "node_modules"),
  ];
  for (const dir of candidates) {
    try {
      const resolved = dir
        ? require.resolve("jsdom", { paths: [dir] })
        : require.resolve("jsdom");
      return require(resolved);
    } catch {
      // try the next candidate
    }
  }
  throw new Error(
    "jsdom is not installed. Try `npm install --prefix /tmp/domtest jsdom` " +
      "or `npm install --prefix ui jsdom`.",
  );
}

const { JSDOM } = loadJsdom();

const out = (line) => process.stdout.write(line + "\n");
let failures = 0;
function assert(condition, label, detail) {
  if (condition) {
    out("ok   - " + label);
  } else {
    failures += 1;
    out("FAIL - " + label + (detail ? "  [" + detail + "]" : ""));
  }
}

const htmlPath = fs.existsSync(path.join(distDir, "index.html"))
  ? path.join(distDir, "index.html")
  : path.join(uiDir, "site", "index.html");
const appPath = path.join(distDir, "app.js");
if (!fs.existsSync(appPath)) {
  out("MISSING " + appPath + " — build the UI first (see the header of this file).");
  process.exit(1);
}

// ---------------------------------------------------------------------------------------
// Fake console API: the JSON shapes console/src/api.rs documents.
// ---------------------------------------------------------------------------------------

const sessions = [
  { session: "probe", status: "running", turns: 3, cost_usd: 0.25, task: "tidy the build" },
  { session: "bench", status: "done", turns: 7, cost_usd: 0.5, task: "benchmark it" },
];
const events = {
  probe: [
    { seq: 0, kind: "system", detail: "you are an agent" },
    { seq: 1, kind: "human", detail: "use make -j4" },
  ],
  bench: [
    { seq: 0, kind: "model", detail: '{"action":"exec","shell":"cargo build"}' },
    { seq: 2, kind: "done", detail: "7 turns, $0.0003" },
  ],
};

const calls = [];
let unauthorized = false;

function respond(status, body) {
  return {
    ok: status >= 200 && status < 300,
    status,
    async text() {
      return typeof body === "string" ? body : JSON.stringify(body);
    },
  };
}

globalThis.fetch = async (url, init = {}) => {
  const method = init.method || "GET";
  calls.push({ url, method, init });
  if (unauthorized) {
    return respond(401, { error: "missing or invalid bearer token" });
  }
  const u = String(url);
  if (u === "/api/sessions" && method === "GET") {
    return respond(200, sessions);
  }
  const detailMatch = u.match(/^\/api\/sessions\/([^/]+)$/);
  if (detailMatch && method === "GET") {
    const id = decodeURIComponent(detailMatch[1]);
    return respond(200, {
      session: id,
      task: id === "bench" ? "benchmark it" : "tidy the build",
      status: id === "bench" ? "done" : "running",
      turns: id === "bench" ? 7 : 3,
      in_tokens: 100,
      out_tokens: 20,
      cached_tokens: 7,
      cost_usd: id === "bench" ? 0.5 : 0.25,
      started: "epoch:200",
      finished: id === "bench" ? "epoch:300" : null,
      summary: id === "bench" ? "all clean" : "still going",
      running: id !== "bench",
    });
  }
  const match = u.match(/^\/api\/sessions\/([^/]+)\/(events|messages|stop)(\?since=(-?\d+))?$/);
  if (match) {
    const id = decodeURIComponent(match[1]);
    const endpoint = match[2];
    const since = match[4];
    if (endpoint === "events") {
      if (since === undefined) {
        return respond(200, events[id] ?? []);
      }
      // Incremental poll: one event after the highest seq already seen.
      return respond(200, [{ seq: Number(since) + 1, kind: "tool", detail: "polled " + id }]);
    }
    if (endpoint === "messages" && method === "POST") {
      return respond(200, { ok: true });
    }
    if (endpoint === "stop" && method === "POST") {
      return respond(200, { ok: true });
    }
  }
  return respond(404, { error: "no such endpoint" });
};

// ---------------------------------------------------------------------------------------
// A DOM and the globals the compiled module reads: `document`, `sessionStorage`,
// `fetch`, timers. (luna reaches the host through the global object.)
// ---------------------------------------------------------------------------------------

const dom = new JSDOM(fs.readFileSync(htmlPath, "utf8"), {
  url: "http://127.0.0.1:18991/",
  runScripts: "outside-only",
});
globalThis.window = dom.window;
globalThis.document = dom.window.document;
globalThis.sessionStorage = dom.window.sessionStorage;
Object.defineProperty(globalThis, "navigator", {
  value: dom.window.navigator,
  configurable: true,
});
for (const name of [
  "HTMLElement",
  "HTMLInputElement",
  "Node",
  "Element",
  "Event",
  "MouseEvent",
  "KeyboardEvent",
  "InputEvent",
  "CustomEvent",
]) {
  if (dom.window[name]) {
    globalThis[name] = dom.window[name];
  }
}

const wait = (ms = 25) => new Promise((resolve) => setTimeout(resolve, ms));
const $ = (selector) => dom.window.document.querySelector(selector);
const $$ = (selector) => [...dom.window.document.querySelectorAll(selector)];

// ---------------------------------------------------------------------------------------
// The test
// ---------------------------------------------------------------------------------------

// 1. No token: the page must ask for one instead of rendering a blank screen.
await import(pathToFileURL(appPath).href);
await wait();
assert($("#token-input") !== null, "no token: token input is shown");
assert($("#connect") !== null, "no token: Connect button is shown");
assert($(".app") === null, "no token: the session panes are not shown");
assert(dom.window.sessionStorage.getItem("orbitToken") === null, "no token: sessionStorage is empty");

// 2. Connect with a pasted token: GET /api/sessions with the bearer header.
const tokenInput = $("#token-input");
tokenInput.value = "devtoken";
tokenInput.dispatchEvent(new dom.window.Event("input", { bubbles: true }));
$("#connect").dispatchEvent(new dom.window.MouseEvent("click", { bubbles: true }));
await wait();

const listCalls = calls.filter((call) => call.url === "/api/sessions");
assert(listCalls.length === 1, "connect: GET /api/sessions was called once", "calls=" + listCalls.length);
assert(
  listCalls[0]?.init?.headers?.Authorization === "Bearer devtoken",
  "connect: Authorization: Bearer devtoken was sent",
  JSON.stringify(listCalls[0]?.init?.headers ?? null),
);
assert(dom.window.sessionStorage.getItem("orbitToken") === "devtoken", "connect: token is kept in sessionStorage");
assert(
  dom.window.location.href.indexOf("devtoken") === -1,
  "connect: token never appears in the URL",
  dom.window.location.href,
);

const rows = $$("#sessions li.session");
assert(rows.length === 2, "sessions: two rows rendered", "rows=" + rows.length);
assert(
  rows.map((row) => row.querySelector(".id")?.textContent).join(",") === "probe,bench",
  "sessions: ids are probe and bench",
  rows.map((row) => row.textContent.trim()).join(" | "),
);
assert($(".app") !== null, "sessions: main panes are shown");
assert($("#sessions li.empty") === null, "sessions: no empty-state row when sessions exist");

// 3. Pick the second session: GET /api/sessions/bench/events from the beginning.
$$("#sessions li.session")[1].dispatchEvent(new dom.window.MouseEvent("click", { bubbles: true }));
await wait();

const detailCalls = calls.filter((call) => call.url.includes("/events"));
assert(detailCalls.length === 1, "select: GET /events was called once", "calls=" + detailCalls.length);
assert(
  detailCalls[0]?.url === "/api/sessions/bench/events",
  "select: the request is for bench and has no `since` on first load",
  detailCalls[0]?.url,
);
assert(
  detailCalls[0]?.init?.headers?.Authorization === "Bearer devtoken",
  "select: the events request carries the bearer header",
);
assert($(".detail-host") !== null, "select: the detail pane exists");
assert($(".pane h2")?.textContent === "bench", "select: the detail header names bench", $(".pane h2")?.textContent);
assert(
  $$("#sessions li.session")[1].classList.contains("selected"),
  "select: the bench row is highlighted",
);
const timeline = $$("#timeline li.ev");
assert(timeline.length === 2, "select: two events rendered", "rows=" + timeline.length);
assert(
  timeline[0]?.querySelector(".kind")?.textContent === "model" &&
    timeline[1]?.querySelector(".kind")?.textContent === "done",
  "select: event kinds are shown",
  timeline.map((row) => row.textContent.trim()).join(" | "),
);
assert(
  timeline[0]?.querySelector(".detail")?.textContent.includes("cargo build"),
  "select: event detail text is shown",
);

// 3b. The session detail endpoint: GET /api/sessions/bench supplies liveness, counters and
//     the model's summary, rendered under the title.
const factCalls = calls.filter((call) => call.url === "/api/sessions/bench");
assert(factCalls.length === 1, "detail: GET /api/sessions/bench was called once", "calls=" + factCalls.length);
assert(
  factCalls[0]?.init?.headers?.Authorization === "Bearer devtoken",
  "detail: the detail request carries the bearer header",
);
assert(
  $(".pane .meta")?.textContent.includes("done · 7 turns · $0.5"),
  "detail: liveness, turns and spend are shown",
  $(".pane .meta")?.textContent,
);
assert($(".pane .summary")?.textContent === "all clean", "detail: the model's summary is shown", $(".pane .summary")?.textContent);

// 4. The timeline polls by absolute seq instead of re-reading everything.
await wait(1700);
const pollCalls = calls.filter((call) => /\/events\?since=2$/.test(call.url));
assert(pollCalls.length >= 1, "poll: GET /events?since=2 was called", "urls=" + calls.map((c) => c.url).join(" "));
assert(
  pollCalls[0]?.init?.headers?.Authorization === "Bearer devtoken",
  "poll: the poll request carries the bearer header",
);
const polled = $$("#timeline li.ev");
assert(polled.length === 3, "poll: the new event was appended", "rows=" + polled.length);
assert(
  polled[2]?.querySelector(".detail")?.textContent === "polled bench",
  "poll: the appended row is the polled event",
  polled[2]?.textContent,
);

// 5. Send a message: POST /api/sessions/bench/messages with {"text": ...}.
const say = $("#say-input");
say.value = "use make -j4";
say.dispatchEvent(new dom.window.Event("input", { bubbles: true }));
$("#send").dispatchEvent(new dom.window.MouseEvent("click", { bubbles: true }));
await wait();

const sendCalls = calls.filter((call) => call.url === "/api/sessions/bench/messages");
assert(sendCalls.length === 1, "send: POST /messages was called once", "calls=" + sendCalls.length);
assert(sendCalls[0]?.method === "POST", "send: it is a POST", sendCalls[0]?.method);
assert(
  sendCalls[0]?.init?.headers?.Authorization === "Bearer devtoken",
  "send: the message request carries the bearer header",
);
let sentText = null;
try {
  sentText = JSON.parse(sendCalls[0]?.init?.body).text;
} catch {
  // asserted below
}
assert(sentText === "use make -j4", "send: the body is {\"text\":\"use make -j4\"}", String(sendCalls[0]?.init?.body));
assert($("#notice")?.textContent === "sent", "send: the page says it was sent", $("#notice")?.textContent);
assert($("#say-input")?.value === "", "send: the input is cleared", $("#say-input")?.value);

// 6. Stop: POST /api/sessions/bench/stop.
$("#stop").dispatchEvent(new dom.window.MouseEvent("click", { bubbles: true }));
await wait();
const stopCalls = calls.filter((call) => call.url === "/api/sessions/bench/stop");
assert(stopCalls.length === 1, "stop: POST /stop was called once", "calls=" + stopCalls.length);
assert(stopCalls[0]?.method === "POST", "stop: it is a POST", stopCalls[0]?.method);
assert($("#notice")?.textContent === "stop requested", "stop: the page says a stop was requested", $("#notice")?.textContent);

// 7. A 401 sends the page back to the token form and drops the stale token.
unauthorized = true;
$$("#sessions li.session")[0].dispatchEvent(new dom.window.MouseEvent("click", { bubbles: true }));
await wait();
assert($("#token-input") !== null, "401: the token form is shown again");
assert($("#auth-notice")?.textContent.includes("invalid or expired token"), "401: the page explains why", $("#auth-notice")?.textContent);
assert($(".app") === null, "401: the session panes are gone");
assert(dom.window.sessionStorage.getItem("orbitToken") === null, "401: the stale token was removed");

// 8. A reload keeps the token: a page opened with sessionStorage already set must load
//    straight into the session list without asking again.
calls.length = 0;
unauthorized = false; // a fresh page with a still-valid token
const dom2 = new JSDOM(fs.readFileSync(htmlPath, "utf8"), {
  url: "http://127.0.0.1:18991/",
  runScripts: "outside-only",
});
dom2.window.sessionStorage.setItem("orbitToken", "devtoken");
globalThis.window = dom2.window;
globalThis.document = dom2.window.document;
globalThis.sessionStorage = dom2.window.sessionStorage;
for (const name of ["HTMLElement", "HTMLInputElement", "Node", "Element", "Event", "MouseEvent", "InputEvent"]) {
  if (dom2.window[name]) {
    globalThis[name] = dom2.window[name];
  }
}
// Node caches a file:// module by path (a query does not create a second instance), so the
// fresh "page load" is imported as a data: URL: same bundle, new module instance.
const bundle = fs.readFileSync(appPath, "utf8");
await import("data:text/javascript;base64," + Buffer.from(bundle).toString("base64"));
await wait();
assert(
  dom2.window.document.querySelector("#token-input") === null,
  "restore: token from sessionStorage skips the token form",
);
assert(
  dom2.window.document.querySelectorAll("#sessions li.session").length === 2,
  "restore: the session list is loaded after the reload",
);
assert(
  calls.some((call) => call.url === "/api/sessions"),
  "restore: the reload fetched /api/sessions",
);

out("");
if (failures === 0) {
  out("PASS — all wire assertions held");
  process.exit(0);
} else {
  out("FAIL — " + failures + " assertion(s) failed");
  process.exit(1);
}
