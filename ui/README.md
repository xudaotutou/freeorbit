# FreeOrbit console UI

The browser front end of the console control plane: a session list (with start and delete),
a live timeline, a message box and a stop button, compiled from MoonBit with
[luna.mbt](https://github.com/mizchi/luna) to **one self-contained ES module**. No Node, no
bundler, no npm in production; the console service serves two static files:

```
ui/dist/index.html   the page shell (public: a browser cannot send a header before it loads)
ui/dist/app.js       one ES module, no imports, ~550 KB release
```

The page talks to the JSON API in [`console/`](../console/README.md):

| request | used for |
|---|---|
| `GET /api/sessions` | the session list on the left |
| `GET /api/sessions/{id}` | liveness, counters and the model's summary above the timeline |
| `GET /api/sessions/{id}/events?since=N` | the timeline on the right; `N` is the last `seq` already shown, polled every 1.5 s |
| `POST /api/sessions` `{"task":"…"}` | the **New session** form (start one session) |
| `DELETE /api/sessions/{id}` | the **Delete** button (stop and forget the selected session) |
| `POST /api/sessions/{id}/messages` `{"text":"…"}` | the Send button (one line into the agent's inbox) |
| `POST /api/sessions/{id}/stop` | the Stop button |

Every request carries `Authorization: Bearer <token>`. A `401` clears the token and returns
to the token form with *"invalid or expired token"* instead of retrying or white-screening.

Starting and deleting are the two actions that can be refused by policy, and each refusal is
shown in the console's own words rather than as a generic HTTP error: a `501` means the
deployment is read-only (`ORBIT_LAUNCHER=none`; the New form stays open so the task can be
edited and retried elsewhere), while `400`/`403`/`409`/`404` show the server's `{"error":…}`
sentence. Deleting asks first: the Delete button turns into *"Confirm delete?"* and only a
second click within 3 s sends the request (a repaint, not `window.confirm`).

## Token bootstrap

`/api/*` is deny-by-default, while the page shell is public. The page therefore asks for the
token once:

- the token is read from `sessionStorage["orbitToken"]` on load;
- if it is absent, the page shows a password field and a **Connect** button;
- submitting stores it in `sessionStorage` and loads the data.

`sessionStorage` is deliberate: it is per-tab and disappears when the tab closes. The token
is **never** put in the URL (it would leak through history, request logs and `Referer`) and
**never** in `localStorage` (it would outlive the tab). "Use a different token" in the UI
clears it.

## Build

The MoonBit toolchain is pinned by `moon.mod` (`luna@0.26.2`, `mizchi/js*@0.13.1`,
`mizchi/js_web@0.13.2`); this dependency chain is pre-1.0 and sensitive to the `moonc`
version, so upgrade it deliberately rather than with `moon upgrade`.

```sh
export PATH="$HOME/.moon/bin:$PATH"
cd ui
moon build --target js --release
mkdir -p dist
cp _build/js/release/build/src/src.js dist/app.js
cp site/index.html dist/index.html
```

Or, from the repository root, `make ui` (the same three steps). `ui/dist/` is generated and
git-ignored.

## Run it against a real console

```sh
# from the repository root
export ORBIT_CONSOLE_TOKEN="$(openssl rand -hex 32)"
export ORBIT_HOME="$PWD/.orbit"          # where session directories live
export ORBIT_UI_DIST="$PWD/ui/dist"
export ORBIT_CONSOLE_LISTEN=127.0.0.1:18991
cargo run --release --manifest-path console/Cargo.toml
# orbitd-console listening on http://127.0.0.1:18991
```

Open <http://127.0.0.1:18991/>, paste the token, press Connect. A session appears once
`$ORBIT_HOME/sessions/<id>/meta.json` exists (the host writes it); its timeline is the
session's `transcript.json` plus its task ledger. The console's own README has the full
environment and security model.

If the token is lost, restarting the console with a new `ORBIT_CONSOLE_TOKEN` is enough — the
page notices the 401, drops the old token and asks again.

## Test

`node ui/test/wire.test.mjs` runs ~100 assertions against jsdom with a stubbed `fetch`: the
token form, the header, `sessionStorage`, the `?since=` poll, the create/delete flows and every
refusal the API can return.

**jsdom proves the DOM, not the browser.** Rendering, layout, focus and a real network stack
are not covered; a Playwright job would be the next step and belongs in CI (the development
container has no `libglib`/`nss`, so it cannot run a browser locally).


`test/wire.test.mjs` drives the compiled bundle in [jsdom](https://github.com/jsdom/jsdom)
with a stubbed `fetch` that returns the exact JSON shapes `console/src/api.rs` documents. It
asserts the whole wiring: the no-token form, the bearer header, the rendered session list,
selection loading `/api/sessions/{id}` and `/events`, incremental polling (`?since=`), Send
POSTing `{"text":…}`, Stop POSTing, the 401 path, token restore from `sessionStorage`, and
the two session-management actions: New → inline form → `POST /api/sessions` (the body, the
in-flight double-submit guard, the `201` refresh/select/"started" path, and the `501`
read-only and `409` refusals shown verbatim with the form kept open), and Delete → the 3 s
"Confirm delete?" step → one `DELETE` → row removed / detail cleared / polling stopped, plus
the `409` refusal leaving the list untouched and the 401 path for both actions.

```sh
# from the repository root, after building ui/dist
node ui/test/wire.test.mjs
```

jsdom is not a package dependency of this repository. The test looks for it next to the
repository first and then in `/tmp/domtest/node_modules`; if neither has it:

```sh
npm install --prefix /tmp/domtest jsdom
```

The test does not need a server, a network, or a real console. jsdom proves the DOM and the
request wiring, not real-browser rendering — a Playwright job for that belongs in CI (the
dev container here lacks `libglib`/`nss`).

## Implementation notes

- **HTTP.** The calls use `mizchi/js_web/http`'s `fetch` (the same function as the browser's
  `fetch`) driven by `@js.run_async`, rather than luna's `Window::fetch`: luna's wrapper
  needs a `RequestInit` from `mizchi/js_web/http` and is itself `async`, so using the `http`
  module directly takes a plain `Map` of headers and gives a `Response` with `status`/`ok`/
  `text()`. Every request is one async call whose continuation sets signals — no state
  machine in the rendering code. Both paths end in the global `fetch`, which is exactly what
  the test stubs.
- **One root effect.** Rendering is a single effect over a few signals (`token`, `phase`,
  `sessions`, `selected`, `events`, `detail`, `meta`, `notice`), so a shape change (a new session
  appears, events are appended) needs no separate `render_to` container machinery. The panes
  are small enough that a re-render is cheaper than the plumbing. The focused element and the
  draft message survive a repaint (the input's value comes from a `Ref`, and focus is
  restored by id) so a poll does not interrupt typing.
- **Polling.** `since` is the absolute `seq` of the last event shown, so paging composes; a
  poll returns only new rows and an empty answer changes no signal, which means no repaint.
  A failed poll is retried on the next tick rather than shown as a banner.
- **States, never a blank page.** no token → token form; loading → "Loading sessions…";
  request failure → message + Retry; no sessions → "No sessions yet"; no selection → "Select
  a session"; empty timeline → "No events yet."; failed timeline → message + Retry.
- **The luna gotchas that cost the most time**, in case the page is ever rewritten:
  element constructors take children positionally (`div(class="x") <| []`, not
  `div(class="x")`); a region whose *shape* changes needs `render_to` plus an `effect`, because
  a tree built by the constructors is built once; and `ref_?` has awkward inference, so finding
  the container by id is simpler than capturing it. `text_dyn` is for changing text only.
- **`ui/site/index.html` is the source page** (styles + `<div id="app">` + the module
  script). Serve `ui/dist`, which `make ui` assembles; don't point the console at `ui/site`:
  the compiled module is only ever written next to a copy of the page in `ui/dist`.
