# UI spike: luna.mbt as the console front end

Status: spike complete, verified in a real DOM. This records what worked, what needed a
workaround, and what it costs — the basis for P1-5.

The spike is [`ui/`](../ui/): a session list, a timeline that re-renders on selection, a
message box and a stop button. Data is injected as JSON (`window.__ORBIT_DATA_JSON__`) so the
rendering path is real while the console API (P1-4) does not exist yet.

## What was measured

| Item | Result |
|---|---|
| Toolchain | luna 0.26.2 resolves and compiles with **our** moonc `v1.0.0-rc1` / moon `0.1.20261126`, although luna's README pins 0.10.19 |
| Output | one self-contained ES module, **no external imports, no bundler, no npm, no Node** |
| Bundle size | 349 KB release for the console (86 KB for the hello-world counter) |
| Rendering | verified in jsdom: 2 sessions render, the timeline shows the right events |
| Interaction | clicking a session **re-renders the detail pane** with that session's events |
| Assets | one `index.html` + one `app.js`; a Rust service can serve both as static files |

## What needed a workaround

Three rough edges, each with the pattern that works:

1. **Element constructors take children positionally.** `div(class="x")` does not compile —
   it needs `div(class="x") <| []` or `<| [children]`. Easy once seen, invisible in the
   README examples.
2. **A static tree does not update when its *shape* changes.** `text_dyn` handles changing
   text, but a list whose length changes needs a container plus `render_to` (which clears and
   re-mounts) driven by `effect`. Pattern used here:

   ```moonbit
   let pane = div(id="detail-body") <| [detail_body(sessions, 0)]
   let _ = effect(fn() {
     let idx = selected.get()          // reading the signal subscribes this effect
     match document().getElementById("detail-body") {
       Some(el) => render_to(el, detail_body(sessions, idx))
       None => ()
     }
   })
   pane
   ```

3. **`ref_?` type inference is awkward** (`(Element) -> Unit?` in the error, `(Element) ->
   Unit` in the alias). The id-lookup pattern above avoids the callback entirely and is
   simpler to read.

Two API gaps to remember:

- **No typed `input.value`.** Read it as
  `ev.target().as_any()._get("value").to_string()`. Worth wrapping in a one-line helper.
- **Reading a JS global** is `@js.globalThis()._get("name")`, then `.to_string()` or
  `.cast::<T>()`. `Window::fetch` exists (`@mizchi/js_browser/dom`) but needs
  `RequestInit` from `js_core`, so the HTTP calls land with P1-4.

## What this says about the architecture

- The console front end is **static files**: no Node in production, no bundler, no container
  image of its own. `orbitd-ui` or the console service serves `ui/dist` and the JSON API.
- **One language across the stack** (component, gateway, UI) is real, not aspirational.
- The dependency is **pre-1.0** (0.26.2) and `mizchi/js*` is sensitive to the moonc version
  (its README warns 0.10.20 broke array FFI). The build must **pin moonc in CI** and the
  upgrade must be a deliberate, tested step — not `moon upgrade`.

## Follow-ups before P1-5 is done

- Wire `fetch` to the console API and replace the injected JSON.
- A real-browser e2e job (Playwright) — jsdom proves the DOM, not the browser. The dev
  container here lacks `libglib/gobject/nss`, so this belongs in CI.
- Move the mock data into a fixture shared with the session crate's tests.
