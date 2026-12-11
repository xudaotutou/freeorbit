/// FreeOrbit console — a spike, not the product.
///
/// Proves the shape: luna renders a session list and a timeline from the JSON the console
/// API will serve, and a click can act on a session (request a stop). Data comes from
/// `window.__ORBIT_DATA__` for now, injected by index.html, so the rendering path is real
/// while the HTTP layer is still being built.
///
/// Nothing here decides anything: it shows what happened and forwards what a person asks
/// for. The model never sees this.

using @element {
  div,
  section,
  ul,
  li,
  h1,
  h2,
  span,
  pre,
  button,
  input,
  text,
  text_dyn,
  show,
  render_to,
  events,
  type DomNode,
}

using @resource { signal, on_mount, effect }

/// One event the console shows: the same vocabulary the TUI uses.
struct Event {
  kind : String
  detail : String
}

///|
fn json_string(data : Json, key : String) -> String {
  match data {
    Object(m) =>
      match m.get(key) {
        Some(String(s)) => s
        Some(Number(n, ..)) => n.to_int().to_string()
        _ => ""
      }
    _ => ""
  }
}

///|
fn json_array(data : Json, key : String) -> Array[Json] {
  match data {
    Object(m) =>
      match m.get(key) {
        Some(Array(a)) => a
        _ => []
      }
    _ => []
  }
}

///|
/// The data the console API will serve, injected as a JSON string by index.html so the
/// rendering path is exercised before the HTTP layer exists.
fn read_data() -> Json {
  let raw : String = @js.globalThis()._get("__ORBIT_DATA_JSON__").to_string()
  try {
    @json.parse(raw)
  } catch {
    _ => Json::object(Map::Map([]))
  }
}

/// The timeline for one session, as rows a person can read.
fn timeline_rows(events : Array[Event]) -> Array[DomNode] {
  let rows : Array[DomNode] = []
  for e in events {
    rows.push(
      li(class="ev") <|
        [
          span(class="kind") <| [text(e.kind)],
          span(class="detail") <| [text(" " + e.detail)],
        ],
    )
  }
  rows
}

///|
fn session_rows(sessions : Array[Json], selected : @resource.Signal[Int]) -> Array[DomNode] {
  let rows : Array[DomNode] = []
  let mut i = 0
  for s in sessions {
    let idx = i
    let id = json_string(s, "session")
    let status = json_string(s, "status")
    let turns = json_string(s, "turns")
    rows.push(
      li(
        class="session",
        dyn_class=fn() {
          if selected.get() == idx {
            "session selected"
          } else {
            "session"
          }
        },
        on=events().click(fn(_) { selected.set(idx) }),
      ) <|
        [
          span(class="id") <| [text(id)],
          span(class="status") <| [text(" " + status)],
          span(class="turns") <| [text(" " + turns + " turns")],
        ],
    )
    i = i + 1
  }
  rows
}

/// The selected session's title, in the user's terms.
fn session_title(sessions : Array[Json], idx : Int) -> String {
  if sessions.length() == 0 {
    return "No session yet"
  }
  let i = if idx < sessions.length() {
    idx
  } else {
    0
  }
  json_string(sessions[i], "session")
}

///|
fn events_of(sessions : Array[Json], idx : Int) -> Array[Event] {
  let out : Array[Event] = []
  if sessions.length() == 0 {
    return out
  }
  let i = if idx < sessions.length() {
    idx
  } else {
    0
  }
  for e in json_array(sessions[i], "events") {
    out.push({ kind: json_string(e, "kind"), detail: json_string(e, "detail") })
  }
  out
}

/// The part that changes when a different session is selected.
fn detail_body(sessions : Array[Json], idx : Int) -> DomNode {
  div(class="detail-body") <|
    [
      h2() <| [text(session_title(sessions, idx))],
      ul(id="timeline") <| timeline_rows(events_of(sessions, idx)),
    ]
}

/// A pane that re-renders itself when the selection changes.
///
/// Luna's element constructors build a tree once, so a region whose *shape* changes is a
/// container plus `render_to` (which clears and re-mounts) driven by an effect. The
/// container is found by id rather than captured through `ref_`, which keeps the callback
/// types simple.
fn detail_pane(sessions : Array[Json], selected : @resource.Signal[Int]) -> DomNode {
  let pane = div(id="detail-body", class="detail") <| [detail_body(sessions, 0)]
  let _ = effect(fn() {
    // Reading the signal here is what subscribes this effect to it.
    let idx = selected.get()
    match @doc.document().getElementById("detail-body") {
      Some(el) => render_to(el, detail_body(sessions, idx))
      None => ()
    }
  })
  pane
}

///|
fn app() -> DomNode {
  let data = read_data()
  let sessions = json_array(data, "sessions")
  let selected = signal(0)
  let draft = signal("")
  // The header line: what this page is, in the user's terms.
  let count = sessions.length()
  div(class="app") <|
    [
      section(class="list") <|
        [
          h1() <| [text("Sessions")],
          ul(id="sessions") <| session_rows(sessions, selected),
          span(class="hint") <|
            [text_dyn(fn() { count.to_string() + " total" })],
        ],
      section(class="detail-host") <|
        [
          detail_pane(sessions, selected),
          div(class="say") <|
            [
              input(
                class="say-input",
                placeholder="say something to this session",
                dyn_value=fn() { draft.get() },
                on=events().input(fn(ev) {
                  // The typed accessor for `value` is not exposed; read it off the element.
                  let value : String = ev.target().as_any()._get("value").to_string()
                  draft.set(value)
                }),
              ),
              button(
                class="stop",
                on=events().click(fn(_) {
                  // The console API's endpoint; wired when the API lands (P1-4).
                  let id = if sessions.length() == 0 {
                    "(none)"
                  } else {
                    let idx = if selected.get() < sessions.length() {
                      selected.get()
                    } else {
                      0
                    }
                    json_string(sessions[idx], "session")
                  }
                  println("stop requested for session " + id)
                }),
              ) <|
                [text("Stop")],
            ],
        ],
    ]
}

///|
fn main {
  let doc = @doc.document()
  match doc.getElementById("app") {
    Some(el) => {
      on_mount(fn() { println("console mounted") })
      render_to(el, app())
    }
    None => println("no #app element")
  }
}
