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

// The mutable list the fake `GET /api/sessions` returns: a create appends to it and a delete
// removes from it, the same way the console's list follows the launcher. The restore test
// resets it to the original two rows before reloading.
const originalSessions = sessions.slice();
let sessionList = sessions.slice();

// What the fake `POST /api/sessions` and `DELETE /api/sessions/{id}` answer. The tests set
// these to reproduce the refusal statuses the console documents (501 read-only deployment,
// 409 not ours, 403 quota, 400 bad body) without needing a real launcher.
let createStatus = 201;
let createError = { error: "this deployment does not start sessions" };
let deleteStatus = 200;
let deleteError = { error: "not started by this console" };
// The exact 501 body a real `ORBIT_LAUNCHER=none` console returns (304 bytes, both POST and
// DELETE); the 501 test asserts the page shows it byte for byte under its read-only note.
const READ_ONLY_ERROR =
  "this deployment does not start sessions: ORBIT_LAUNCHER=none is the read-only default. " +
  "Restart the console with ORBIT_LAUNCHER=local (and a container runtime it may call) or " +
  "ORBIT_LAUNCHER=k8s (and a kubectl it may call) to enable starting sessions. Everything " +
  "else on this API keeps working.";
// A deferred create response lets a test look at the page while the request is in flight.
let deferNextCreate = false;
let releaseCreate = null;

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
    return respond(200, sessionList);
  }
  if (u === "/api/sessions" && method === "POST") {
    let body = {};
    try {
      body = JSON.parse(init.body ?? "{}");
    } catch {
      // asserted by the test through calls[]
    }
    const reply = () => {
      if (createStatus !== 201) {
        return respond(createStatus, createError);
      }
      const id = "fresh";
      sessionList.push({
        session: id,
        status: "running",
        turns: 0,
        cost_usd: 0,
        task: body.task ?? "",
      });
      return respond(201, { session: id, backend: "local", containers: ["c1", "c2"] });
    };
    if (deferNextCreate) {
      deferNextCreate = false;
      return await new Promise((resolve) => {
        releaseCreate = () => resolve(reply());
      });
    }
    return reply();
  }
  const deleteMatch = u.match(/^\/api\/sessions\/([^/]+)$/);
  if (deleteMatch && method === "DELETE") {
    const id = decodeURIComponent(deleteMatch[1]);
    if (deleteStatus !== 200) {
      return respond(deleteStatus, deleteError);
    }
    const index = sessionList.findIndex((row) => row.session === id);
    if (index >= 0) {
      sessionList.splice(index, 1);
    }
    return respond(200, { ok: true, session: id, backend: "local", stopped: ["c1"] });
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
      harness: "minimal",
      component_sha256: "abc123",
      subtasks:
        id === "bench"
          ? [
              { id: 1, kind: "agent", harness: "plan", at: "agents/agent-1", state: "done" },
              { id: 2, kind: "shell", harness: null, at: "log/tasks/2.out", state: "done" },
            ]
          : [],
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
const click = (element) =>
  element.dispatchEvent(new dom.window.MouseEvent("click", { bubbles: true }));
const typeInto = (element, value) => {
  element.value = value;
  element.dispatchEvent(new dom.window.Event("input", { bubbles: true }));
};
// Fill the token form and press Connect (used again after a 401 has sent the page back).
async function connectWithToken(value = "devtoken") {
  const field = $("#token-input");
  field.value = value;
  field.dispatchEvent(new dom.window.Event("input", { bubbles: true }));
  $("#connect").dispatchEvent(new dom.window.MouseEvent("click", { bubbles: true }));
  await wait();
}
const sessionIds = () =>
  $$("#sessions li.session").map((row) => row.querySelector(".id")?.textContent);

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
assert(
  $(".pane .meta")?.textContent.includes("loop minimal"),
  "select: the meta line names the harness that ran the session",
  $(".pane .meta")?.textContent,
);
const subtasks = $$(".pane .subtasks li").map((row) => row.textContent.trim());
assert(
  subtasks.length === 2 && subtasks[0] === "agent · plan · done" && subtasks[1] === "shell · done",
  "select: each delegated subtask is listed with the loop that ran it",
  "subtasks=" + JSON.stringify(subtasks),
);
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

// 7. New session: New opens an inline form; Create POSTs {"task":…} once, then refreshes the
//    list, selects the new session and says "started <id>".
let mark = calls.length;
click($("#new-session"));
await wait();
assert($("#new-task") !== null, "new: New opens the inline task form");
assert($("#create-session") !== null && $("#cancel-new") !== null, "new: the form has Create and Cancel");
assert($("#new-session") === null, "new: the New button is replaced by the form");

deferNextCreate = true;
typeInto($("#new-task"), "rotate the logs");
click($("#create-session"));
await wait();
const postCalls = () =>
  calls.filter((call) => call.url === "/api/sessions" && call.method === "POST");
assert(postCalls().length === 1, "new: POST /api/sessions was called once", "calls=" + postCalls().length);
assert(
  postCalls()[0]?.init?.headers?.Authorization === "Bearer devtoken",
  "new: the create request carries the bearer header",
  JSON.stringify(postCalls()[0]?.init?.headers ?? null),
);
let createBody = null;
try {
  createBody = JSON.parse(postCalls()[0]?.init?.body);
} catch {
  // asserted below
}
assert(
  createBody !== null && Object.keys(createBody).join(",") === "task" && createBody.task === "rotate the logs",
  "new: the body is {\"task\":\"rotate the logs\"} and nothing else",
  String(postCalls()[0]?.init?.body),
);
assert($("#create-session")?.disabled === true, "new: Create is disabled while the request is in flight");
// A second click while the first request is in flight must not start a second session.
click($("#create-session"));
await wait();
assert(postCalls().length === 1, "new: a second click does not POST twice", "calls=" + postCalls().length);

releaseCreate();
await wait(80);
assert($("#new-task") === null && $("#new-session") !== null, "new: a 201 closes the form");
assert(
  sessionIds().includes("fresh"),
  "new: the refreshed list contains the new session",
  sessionIds().join(","),
);
const freshRow = $$("#sessions li.session").find(
  (row) => row.querySelector(".id")?.textContent === "fresh",
);
assert(freshRow?.classList.contains("selected"), "new: the new session is selected");
assert($("#notice")?.textContent === "started fresh", "new: the page says started <id>", $("#notice")?.textContent);
assert($(".pane h2")?.textContent === "fresh", "new: the detail pane shows the new session", $(".pane h2")?.textContent);
const freshEventCalls = calls
  .slice(mark)
  .filter((call) => call.url === "/api/sessions/fresh/events");
assert(freshEventCalls.length === 1, "new: the new session's timeline is loaded", "calls=" + freshEventCalls.length);
assert(
  !calls.some((call) => /\/api\/sessions\/fresh\/events\?since=/.test(String(call.url))),
  "new: the first timeline load starts from an empty since",
);

// 8. A read-only deployment (501): the console's own sentence is shown, the form stays open
//    so the task can be edited and retried — this is not a network failure.
createStatus = 501;
createError = { error: READ_ONLY_ERROR };
click($("#new-session"));
await wait();
typeInto($("#new-task"), "try again");
click($("#create-session"));
await wait();
assert(
  $("#notice")?.textContent === "read-only deployment: " + READ_ONLY_ERROR,
  "new 501: the server's error is shown verbatim under a read-only note",
  $("#notice")?.textContent,
);
assert(
  $("#notice")?.textContent.includes("does not start sessions"),
  "new 501: the refusal sentence is visible",
  $("#notice")?.textContent,
);
assert(
  $("#notice")?.textContent.includes("read-only deployment"),
  "new 501: the refusal is explained as a read-only deployment",
  $("#notice")?.textContent,
);
assert(
  !$("#notice")?.textContent.includes("could not reach the console"),
  "new 501: a 501 is not classified as a network error",
  $("#notice")?.textContent,
);
assert($("#new-task") !== null, "new 501: the form is still open for a retry");
assert($("#new-task")?.value === "try again", "new 501: the typed task is kept", $("#new-task")?.value);

// 9. A 409 (the console refuses the request for its own reason): show the error sentence.
createStatus = 409;
createError = { error: 'session "probe" already exists' };
typeInto($("#new-task"), "collide");
click($("#create-session"));
await wait();
assert(
  $("#notice")?.textContent === 'could not start a session (HTTP 409): session "probe" already exists',
  "new 409: the server's error is shown verbatim",
  $("#notice")?.textContent,
);
assert($("#new-task") !== null, "new 409: the form is still open");
click($("#cancel-new"));
await wait();
assert($("#new-task") === null && $("#new-session") !== null, "new: Cancel closes the form without creating anything");
createStatus = 201;

// 10. Delete: the first click only arms "Confirm delete?" (and reverts after 3 s); the second
//     click DELETEs exactly once; a 200 removes the row and clears the detail pane.
mark = calls.length;
click($$("#sessions li.session").find((row) => row.querySelector(".id")?.textContent === "probe"));
await wait();
assert($("#delete-session")?.textContent === "Delete", "delete: the button starts out as Delete", $("#delete-session")?.textContent);
assert(
  $$("#sessions li.session").find((row) => row.querySelector(".id")?.textContent === "probe")?.classList.contains("selected"),
  "delete: the Delete button belongs to the selected session",
);
click($("#delete-session"));
await wait();
assert($("#delete-session")?.textContent === "Confirm delete?", "delete: the first click asks for confirmation", $("#delete-session")?.textContent);
assert(
  calls.filter((call) => call.method === "DELETE").length === 0,
  "delete: the first click sends no request",
);
await wait(3300);
assert(
  $("#delete-session")?.textContent === "Delete",
  "delete: the confirmation reverts after 3 s without a second click",
  $("#delete-session")?.textContent,
);
assert(calls.filter((call) => call.method === "DELETE").length === 0, "delete: the reverted confirmation sent nothing");
click($("#delete-session"));
await wait();
click($("#delete-session"));
await wait();
const deleteCalls = calls.slice(mark).filter((call) => call.method === "DELETE");
assert(deleteCalls.length === 1, "delete: one DELETE was sent", "calls=" + deleteCalls.length);
assert(deleteCalls[0]?.url === "/api/sessions/probe", "delete: the request names the selected session", deleteCalls[0]?.url);
assert(
  deleteCalls[0]?.init?.headers?.Authorization === "Bearer devtoken",
  "delete: the DELETE carries the bearer header",
);
assert(!sessionIds().includes("probe"), "delete: the row is gone from the list", sessionIds().join(","));
assert($(".pane h2") === null, "delete: the detail pane was cleared");
assert(
  $(".pane .hint")?.textContent === "Select a session on the left.",
  "delete: the pane asks for a selection",
  $(".pane .hint")?.textContent,
);
assert($("#notice")?.textContent === "stopped probe", "delete: the page says stopped <id>", $("#notice")?.textContent);

// 11. Deleting the selected session stops its timeline polling: no more events requests.
const pollsAfterDelete = calls.filter((call) =>
  String(call.url).startsWith("/api/sessions/probe/events?since="),
).length;
await wait(1700);
assert(
  calls.filter((call) => String(call.url).startsWith("/api/sessions/probe/events?since=")).length ===
    pollsAfterDelete,
  "delete: polling for the deleted session stopped",
);

// 12. A 409 from DELETE (started by someone else): show the error, leave the list alone.
mark = calls.length;
click($$("#sessions li.session").find((row) => row.querySelector(".id")?.textContent === "bench"));
await wait();
deleteStatus = 409;
deleteError = {
  error: 'session "bench" was not started by this console, so it cannot be stopped here',
};
click($("#delete-session"));
await wait();
assert($("#delete-session")?.textContent === "Confirm delete?", "delete 409: the confirmation still arms first");
click($("#delete-session"));
await wait();
assert(
  calls.slice(mark).filter((call) => call.method === "DELETE").length === 1,
  "delete 409: one DELETE was sent",
);
assert(
  $("#notice")?.textContent ===
    'could not delete the session (HTTP 409): session "bench" was not started by this console, so it cannot be stopped here',
  "delete 409: the server's error is shown verbatim",
  $("#notice")?.textContent,
);
assert(sessionIds().includes("bench"), "delete 409: the row stays in the list", sessionIds().join(","));
assert($(".pane h2")?.textContent === "bench", "delete 409: the session stays selected", $(".pane h2")?.textContent);

// 12b. DELETE on a read-only deployment is the same 501 sentence, again shown verbatim.
deleteStatus = 501;
deleteError = { error: READ_ONLY_ERROR };
click($("#delete-session"));
await wait();
click($("#delete-session"));
await wait();
assert(
  $("#notice")?.textContent === "could not delete the session (HTTP 501): " + READ_ONLY_ERROR,
  "delete 501: the read-only refusal is shown verbatim",
  $("#notice")?.textContent,
);
assert(sessionIds().includes("bench"), "delete 501: the row stays in the list", sessionIds().join(","));
deleteStatus = 200;

// 13. A 401 sends the page back to the token form and drops the stale token.
unauthorized = true;
$$("#sessions li.session")[0].dispatchEvent(new dom.window.MouseEvent("click", { bubbles: true }));
await wait();
assert($("#token-input") !== null, "401: the token form is shown again");
assert($("#auth-notice")?.textContent.includes("invalid or expired token"), "401: the page explains why", $("#auth-notice")?.textContent);
assert($(".app") === null, "401: the session panes are gone");
assert(dom.window.sessionStorage.getItem("orbitToken") === null, "401: the stale token was removed");

// 14. The two new actions follow the same 401 rule: the page returns to the token form.
unauthorized = false;
await connectWithToken();
assert($(".app") !== null, "401: reconnecting restores the session list");
assert(sessionIds().length === 2, "401: the list is reloaded after reconnecting", sessionIds().join(","));

// POST /api/sessions -> 401
unauthorized = true;
click($("#new-session"));
await wait();
typeInto($("#new-task"), "will be refused");
click($("#create-session"));
await wait();
assert($("#token-input") !== null, "401: a create request sends the page back to the token form");
assert(
  $("#auth-notice")?.textContent.includes("invalid or expired token"),
  "401: the create 401 explains why",
  $("#auth-notice")?.textContent,
);
assert(dom.window.sessionStorage.getItem("orbitToken") === null, "401: the create 401 dropped the token");

// DELETE /api/sessions/{id} -> 401
unauthorized = false;
await connectWithToken();
click($$("#sessions li.session")[0]);
await wait();
unauthorized = true;
click($("#delete-session"));
await wait();
assert($("#delete-session")?.textContent === "Confirm delete?", "401: the delete confirmation arms before the request");
click($("#delete-session"));
await wait();
assert($("#token-input") !== null, "401: a delete request sends the page back to the token form");
assert(dom.window.sessionStorage.getItem("orbitToken") === null, "401: the delete 401 dropped the token");

// 15. A reload keeps the token: a page opened with sessionStorage already set must load
//    straight into the session list without asking again.
calls.length = 0;
unauthorized = false; // a fresh page with a still-valid token
sessionList = originalSessions.slice(); // the reload test expects the original two rows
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
