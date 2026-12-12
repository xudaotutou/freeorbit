/// FreeOrbit console — the luna.mbt front end, wired to the orbitd-console JSON API.
///
/// The page asks for the console's bearer token once, keeps it in `sessionStorage` (never
/// in the URL, never in `localStorage`) and then talks to `/api/*` with
/// `Authorization: Bearer …`:
///
/// - `GET  /api/sessions`                       the list on the left;
/// - `GET  /api/sessions/{id}/events?since=N`   the timeline on the right, polled by the
///                                              absolute `seq` it has already seen;
/// - `POST /api/sessions`                       start a session from the New form;
/// - `DELETE /api/sessions/{id}`                stop and forget the selected session;
/// - `POST /api/sessions/{id}/messages`         one line to the agent's inbox;
/// - `POST /api/sessions/{id}/stop`             ask the host to stop the running command.
///
/// Two actions can fail in ways the page must not disguise: a deployment with no launcher
/// answers `501` to both starting and deleting a session (that is the read-only default, not
/// a broken network), and `403`/`409`/`400` answers carry the console's own `{"error": "…"}`
/// sentence, which is shown verbatim.
///
/// A 401 sends the page back to the token form: the token is a shared console secret, and
/// nothing is guessed when it goes stale.
///
/// Nothing here decides anything: it shows what the runtime recorded and forwards what a
/// person asks for. The model never sees this.
///
/// HTTP note: the calls are `mizchi/js_web/http`'s `fetch` driven by `@js.run_async`, not
/// luna's `Window::fetch` — both end in the same browser `fetch`, but the `http` module's
/// version takes a plain `Map` of headers and returns a `Response` with `status`/`ok`
/// fields, which is exactly what this page needs. The whole request is one async call whose
/// continuation sets signals; no state machine leaks into the rendering code.

using @element {
  div,
  section,
  ul,
  li,
  h1,
  h2,
  p,
  span,
  button,
  input,
  textarea,
  text,
  render_to,
  events,
  type DomNode,
}

using @resource { signal, effect }

/// How often the open session's timeline is polled, in milliseconds.
let poll_ms : Int = 1500

/// One row of `GET /api/sessions`.
struct SessionInfo {
  id : String
  status : String
  turns : Int
  task : String
  cost_usd : Double
}

/// `GET /api/sessions/{id}`: the session's counters and the model's closing summary.
struct Subtask {
  kind : String
  harness : String
  state : String
}

/// One row of `subtasks` from the session ledger: which loop approached a delegated task.
/// A `shell` task has no harness of its own ("" here).
struct SessionDetail {
  running : Bool
  status : String
  turns : Int
  cost_usd : Double
  summary : String
  harness : String
  subtasks : Array[Subtask]
}

/// One row of `GET /api/sessions/{id}/events`.
struct TimelineEvent {
  seq : Int
  kind : String
  detail : String
}

/// The page's state. Signals drive one root effect that re-renders the screen whenever any
/// of them changes; the `Ref`s are things that must not trigger a render (the draft text,
/// the polling handle, the last `seq` the timeline has seen).
struct App {
  el : @doc.Element
  token : @resource.Signal[String]
  phase : @resource.Signal[String]
  sessions : @resource.Signal[Array[SessionInfo]]
  selected : @resource.Signal[String]
  events : @resource.Signal[Array[TimelineEvent]]
  detail : @resource.Signal[String]
  meta : @resource.Signal[SessionDetail?]
  notice : @resource.Signal[String]
  /// The inline New-session form is open, and its task draft (a `Ref`: typing does not
  /// repaint). `creating` is a signal because the Create/Cancel buttons must render disabled
  /// while the request is in flight.
  new_open : @resource.Signal[Bool]
  new_task : Ref[String]
  creating : @resource.Signal[Bool]
  /// The Delete button's two-step confirmation. `delete_timer` is the 3 s timer that puts it
  /// back to "Delete"; `deleting` disables it while the DELETE is in flight.
  confirm_delete : @resource.Signal[Bool]
  deleting : @resource.Signal[Bool]
  delete_timer : Ref[@js.Timer?]
  token_draft : Ref[String]
  draft : Ref[String]
  last_seq : Ref[Int]
  poll : Ref[@js.Timer?]
  polling : Ref[Bool]
}

// ---------------------------------------------------------------------------------------
// JSON helpers. The console's rows are small and fixed; hand-reading them keeps the UI free
// of a serialization dependency.
// ---------------------------------------------------------------------------------------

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
fn json_int(data : Json, key : String) -> Int {
  match data {
    Object(m) =>
      match m.get(key) {
        Some(Number(n, ..)) => n.to_int()
        _ => 0
      }
    _ => 0
  }
}

///|
fn json_double(data : Json, key : String) -> Double {
  match data {
    Object(m) =>
      match m.get(key) {
        Some(Number(n, ..)) => n
        _ => 0.0
      }
    _ => 0.0
  }
}

///|
fn json_bool(data : Json, key : String) -> Bool {
  match data {
    Object(m) =>
      match m.get(key) {
        Some(True) => true
        _ => false
      }
    _ => false
  }
}

///|
fn parse_json(body : String) -> Json {
  try {
    @json.parse(body)
  } catch {
    _ => Json::null()
  }
}

/// The `{"error": "..."}` every console error response carries, falling back to the body.
fn api_error(body : String) -> String {
  let message = json_string(parse_json(body), "error")
  if message != "" {
    message
  } else {
    body
  }
}

///|
fn parse_sessions(body : String) -> Array[SessionInfo] {
  let out : Array[SessionInfo] = []
  match parse_json(body) {
    Array(items) =>
      for row in items {
        out.push({
          id: json_string(row, "session"),
          status: json_string(row, "status"),
          turns: json_int(row, "turns"),
          task: json_string(row, "task"),
          cost_usd: json_double(row, "cost_usd"),
        })
      }
    _ => ()
  }
  out
}

/// The `subtasks` array of a session detail, as the API sends it. A missing array is an
/// empty list: an old console against a new UI, or the other way round, still renders.
fn parse_subtasks(data : Json) -> Array[Subtask] {
  let out : Array[Subtask] = []
  match data {
    Object(m) =>
      match m.get("subtasks") {
        Some(Array(items)) =>
          for row in items {
            out.push({
              kind: json_string(row, "kind"),
              harness: json_string(row, "harness"),
              state: json_string(row, "state"),
            })
          }
        _ => ()
      }
    _ => ()
  }
  out
}

///|
fn parse_detail(body : String) -> SessionDetail? {
  let data = parse_json(body)
  match data {
    Object(_) =>
      Some({
        running: json_bool(data, "running"),
        status: json_string(data, "status"),
        turns: json_int(data, "turns"),
        cost_usd: json_double(data, "cost_usd"),
        summary: json_string(data, "summary"),
        harness: json_string(data, "harness"),
        subtasks: parse_subtasks(data),
      })
    _ => None
  }
}

///|
fn parse_events(body : String) -> Array[TimelineEvent] {
  let out : Array[TimelineEvent] = []
  match parse_json(body) {
    Array(items) =>
      for row in items {
        out.push({
          seq: json_int(row, "seq"),
          kind: json_string(row, "kind"),
          detail: json_string(row, "detail"),
        })
      }
    _ => ()
  }
  out
}

///|
fn max_seq(events : Array[TimelineEvent]) -> Int {
  let mut last = -1
  for event in events {
    if event.seq > last {
      last = event.seq
    }
  }
  last
}

// ---------------------------------------------------------------------------------------
// Token storage. `sessionStorage` is per-tab and cleared when the tab closes; the token is
// deliberately never in the URL (`?token=` leaks through history, logs and Referer) and
// never in `localStorage` (it would outlive the tab).
// ---------------------------------------------------------------------------------------

///|
fn storage() -> @js.Any {
  @js.globalThis()._get("sessionStorage")
}

///|
fn storage_get(key : String) -> String {
  let raw : @js.Any = storage()._call("getItem", [@js.any(key)])
  let value : String? = @core.identity_option(raw)
  match value {
    Some(v) => v
    None => ""
  }
}

///|
fn storage_set(key : String, value : String) -> Unit {
  storage()._call("setItem", [@js.any(key), @js.any(value)]) |> ignore
}

///|
fn storage_remove(key : String) -> Unit {
  storage()._call("removeItem", [@js.any(key)]) |> ignore
}

///|
fn read_token() -> String {
  storage_get("orbitToken")
}

///|
fn save_token(token : String) -> Unit {
  storage_set("orbitToken", token)
}

///|
fn clear_token() -> Unit {
  storage_remove("orbitToken")
}

///|
fn encode_component(value : String) -> String {
  @js.globalThis()._call("encodeURIComponent", [@js.any(value)]).to_string()
}

// ---------------------------------------------------------------------------------------
// HTTP. One call = one async fetch; the continuations run on the JS microtask queue and set
// signals, which is what makes the screen update.
// ---------------------------------------------------------------------------------------

///|
fn request(
  http_method : String,
  path : String,
  token : String,
  body : String?,
  on_done : (Int32, String) -> Unit,
  on_fail : (String) -> Unit,
) -> Unit {
  @js.run_async(async fn() noraise {
    try {
      let headers : Map[String, String] = { "Authorization": "Bearer " + token }
      let response = match body {
        Some(payload) => {
          headers.set("Content-Type", "application/json")
          @http.fetch(path, method_=http_method, headers=headers, body=@js.any(payload))
        }
        None => @http.fetch(path, method_=http_method, headers=headers)
      }
      on_done(response.status, response.text())
    } catch {
      error => on_fail(error.to_string())
    }
  })
}

/// The JSON body of `POST /api/sessions/{id}/messages`.
fn message_body(text : String) -> String {
  let entries : Array[(String, Json)] = [("text", Json::string(text))]
  Json::object(Map::Map(entries)).stringify()
}

/// The JSON body of `POST /api/sessions`: only the task. The id and model are optional on
/// the wire and the form has no fields for them (the console picks the id).
fn new_session_body(task : String) -> String {
  let entries : Array[(String, Json)] = [("task", Json::string(task))]
  Json::object(Map::Map(entries)).stringify()
}

// ---------------------------------------------------------------------------------------
// App methods
// ---------------------------------------------------------------------------------------

/// The token form's Connect button.
fn App::connect(self : App) -> Unit {
  let token = self.token_draft.val.trim().to_owned()
  if token == "" {
    self.notice.set("Paste the console token first.")
    return
  }
  save_token(token)
  self.token.set(token)
  self.token_draft.val = token
  self.notice.set("")
  self.phase.set("loading")
  self.load_sessions()
}

/// Forget the token and go back to the form.
fn App::disconnect(self : App) -> Unit {
  clear_token()
  self.stop_polling()
  self.reset_delete()
  self.token.set("")
  self.phase.set("need-token")
  self.sessions.set([])
  self.selected.set("")
  self.events.set([])
  self.detail.set("idle")
  self.meta.set(None)
  self.notice.set("")
}

/// A 401: the token is wrong or expired. Drop it and ask again instead of retrying.
fn App::reject_token(self : App) -> Unit {
  clear_token()
  self.stop_polling()
  self.reset_delete()
  self.token.set("")
  self.phase.set("need-token")
  self.sessions.set([])
  self.selected.set("")
  self.events.set([])
  self.detail.set("idle")
  self.meta.set(None)
  self.notice.set("invalid or expired token — connect again")
}

/// `GET /api/sessions`; also the loading and retry entry point.
fn App::load_sessions(self : App) -> Unit {
  let token = self.token.get()
  if token == "" {
    return
  }
  self.phase.set("loading")
  self.notice.set("")
  request("GET", "/api/sessions", token, None, fn(status, body) {
    if status == 401 {
      self.reject_token()
      return
    }
    if status != 200 {
      self.phase.set("error")
      self.notice.set(
        "could not load sessions (HTTP " + status.to_string() + "): " +
        api_error(body),
      )
      return
    }
    let sessions = parse_sessions(body)
    self.sessions.set(sessions)
    self.phase.set("ready")
    self.notice.set("")
  }, fn(message) {
    self.phase.set("error")
    self.notice.set("could not reach the console: " + message)
  })
}

/// Pick a session: reset its timeline, load it from the beginning, then poll for more.
fn App::select(self : App, id : String) -> Unit {
  self.stop_polling()
  // A pending "Confirm delete?" belongs to the session that was selected before.
  self.reset_delete()
  self.selected.set(id)
  self.events.set([])
  self.detail.set("loading")
  self.meta.set(None)
  self.notice.set("")
  self.last_seq.val = -1
  self.load_facts()
  self.load_events()
  self.start_polling()
}

/// `GET /api/sessions/{id}` — liveness, counters and the closing summary. Its failure is
/// not fatal: the timeline and the actions still work with the data the list carried.
fn App::load_facts(self : App) -> Unit {
  let token = self.token.get()
  let id = self.selected.get()
  if token == "" || id == "" {
    return
  }
  request("GET", "/api/sessions/" + encode_component(id), token, None, fn(status, body) {
    if status == 401 {
      self.reject_token()
      return
    }
    if status != 200 || self.selected.get() != id {
      return
    }
    self.meta.set(parse_detail(body))
  }, fn(_message) { () })
}

/// `GET /api/sessions/{id}/events` — everything the timeline has not shown yet.
fn App::load_events(self : App) -> Unit {
  let token = self.token.get()
  let id = self.selected.get()
  if token == "" || id == "" {
    return
  }
  self.detail.set("loading")
  request(
    "GET",
    "/api/sessions/" + encode_component(id) + "/events",
    token,
    None,
    fn(status, body) {
      if status == 401 {
        self.reject_token()
        return
      }
      // A slower response for a session the person has already left is not shown.
      if self.selected.get() != id {
        return
      }
      if status != 200 {
        self.detail.set("error")
        self.notice.set(
          "could not load events (HTTP " + status.to_string() + "): " +
          api_error(body),
        )
        return
      }
      let fresh = parse_events(body)
      self.last_seq.val = max_seq(fresh)
      self.detail.set("ready")
      self.events.set(fresh)
    },
    fn(message) {
      if self.selected.get() != id {
        return
      }
      self.detail.set("error")
      self.notice.set("could not load events: " + message)
    },
  )
}

/// One poll: only events with a `seq` greater than the last one already shown.
fn App::poll_events(self : App) -> Unit {
  let token = self.token.get()
  let id = self.selected.get()
  // Only poll once the initial timeline loaded: until then there is no `seq` to page from,
  // and after a failed load the Retry button in the timeline is the way back in.
  if token == "" || id == "" || self.polling.val || self.detail.get() != "ready" {
    return
  }
  self.polling.val = true
  request(
    "GET",
    "/api/sessions/" + encode_component(id) + "/events?since=" +
    self.last_seq.val.to_string(),
    token,
    None,
    fn(status, body) {
      self.polling.val = false
      if status == 401 {
        self.reject_token()
        return
      }
      if self.selected.get() != id || status != 200 {
        return
      }
      let fresh = parse_events(body)
      if fresh.length() == 0 {
        return
      }
      let merged : Array[TimelineEvent] = []
      for event in self.events.get() {
        merged.push(event)
      }
      for event in fresh {
        merged.push(event)
      }
      let last = max_seq(fresh)
      if last > self.last_seq.val {
        self.last_seq.val = last
      }
      self.events.set(merged)
    },
    fn(_message) {
      // A failed poll is not worth a banner: the next tick retries.
      self.polling.val = false
    },
  )
}

///|
fn App::start_polling(self : App) -> Unit {
  self.stop_polling()
  let timer = @js.setInterval(fn() { self.poll_events() }, poll_ms)
  self.poll.val = Some(timer)
}

///|
fn App::stop_polling(self : App) -> Unit {
  match self.poll.val {
    Some(timer) => {
      @js.clearInterval(timer)
      self.poll.val = None
    }
    None => ()
  }
}

/// `POST /api/sessions/{id}/messages` — one line to the agent's inbox.
fn App::send(self : App) -> Unit {
  let token = self.token.get()
  let id = self.selected.get()
  if token == "" || id == "" {
    return
  }
  let text = self.draft.val.trim().to_owned()
  if text == "" {
    self.notice.set("Nothing to send.")
    return
  }
  self.draft.val = ""
  request(
    "POST",
    "/api/sessions/" + encode_component(id) + "/messages",
    token,
    Some(message_body(text)),
    fn(status, body) {
      if status == 401 {
        self.reject_token()
        return
      }
      if status == 200 || status == 201 {
        self.draft.val = ""
        self.notice.set("sent")
      } else {
        self.draft.val = text
        self.notice.set(
          "could not send (HTTP " + status.to_string() + "): " + api_error(body),
        )
      }
    },
    fn(message) {
      self.draft.val = text
      self.notice.set("could not send: " + message)
    },
  )
}

/// `POST /api/sessions/{id}/stop` — ask the host to stop the running command.
fn App::stop_session(self : App) -> Unit {
  let token = self.token.get()
  let id = self.selected.get()
  if token == "" || id == "" {
    return
  }
  request(
    "POST",
    "/api/sessions/" + encode_component(id) + "/stop",
    token,
    None,
    fn(status, body) {
      if status == 401 {
        self.reject_token()
        return
      }
      if status == 200 {
        self.notice.set("stop requested")
      } else {
        self.notice.set(
          "could not request a stop (HTTP " + status.to_string() + "): " +
          api_error(body),
        )
      }
    },
    fn(message) {
      self.notice.set("could not request a stop: " + message)
    },
  )
}

// --- new session -------------------------------------------------------------------------
//
// The New button swaps itself for an inline form (one task textarea + Create/Cancel). The
// form is a signal-driven shape change rendered by the same root effect, not a dialog: a
// browser modal (`window.confirm`, `alert`) would block the page and cannot be driven from a
// test, and the server's refusals have sentences worth showing in place.

/// Show the inline task form.
fn App::open_new(self : App) -> Unit {
  self.new_task.val = ""
  self.creating.set(false)
  self.new_open.set(true)
  self.notice.set("")
}

/// Close the form without starting anything.
fn App::cancel_new(self : App) -> Unit {
  self.new_open.set(false)
  self.new_task.val = ""
  self.creating.set(false)
}

/// `POST /api/sessions` — start one session from the inline form.
///
/// The statuses the console documents are handled by their meaning, not as "an HTTP error":
/// `201` closes the form and selects the new session, `501` says the deployment is read-only
/// in the console's own words (the form stays open for an edited retry), and `400`/`403`/
/// `409` show the `error` sentence verbatim. `creating` guards against a double submit.
fn App::create_new(self : App) -> Unit {
  let token = self.token.get()
  if token == "" || self.creating.get() {
    return
  }
  let task = self.new_task.val.trim().to_owned()
  if task == "" {
    self.notice.set("Describe the task first.")
    return
  }
  self.creating.set(true)
  self.notice.set("")
  request("POST", "/api/sessions", token, Some(new_session_body(task)), fn(status, body) {
    self.creating.set(false)
    if status == 401 {
      self.reject_token()
      return
    }
    if status == 201 {
      let id = json_string(parse_json(body), "session")
      self.new_open.set(false)
      self.new_task.val = ""
      if id == "" {
        // A 201 without an id is not worth guessing about: the list refresh is the way in.
        self.load_sessions()
      } else {
        self.after_create(id)
      }
      return
    }
    if status == 501 {
      // A read-only deployment answers 501 on purpose. Show its sentence; do not classify
      // this as "could not reach the console" and do not close the form.
      self.notice.set("read-only deployment: " + api_error(body))
      return
    }
    self.notice.set(
      "could not start a session (HTTP " + status.to_string() + "): " + api_error(body),
    )
  }, fn(message) {
    self.creating.set(false)
    self.notice.set("could not reach the console: " + message)
  })
}

/// Refresh the list after a `201`, then select the new session: its timeline starts from an
/// empty `since` (the list refresh deliberately does not blank the page with the loading
/// view — the current list is still usable).
fn App::after_create(self : App, id : String) -> Unit {
  let token = self.token.get()
  request("GET", "/api/sessions", token, None, fn(status, body) {
    if status == 401 {
      self.reject_token()
      return
    }
    if status == 200 {
      self.sessions.set(parse_sessions(body))
    }
    self.phase.set("ready")
    self.select(id)
    // `select` clears the notice; the start confirmation is the one thing this path has to
    // say, so it goes last.
    self.notice.set("started " + id)
  }, fn(_message) {
    // The POST already succeeded; the list refresh failing must not erase that fact.
    self.phase.set("ready")
    self.select(id)
    self.notice.set("started " + id)
  })
}

// --- delete session ----------------------------------------------------------------------

/// Drop the delete confirmation and cancel its timer, if one is pending.
fn App::reset_delete(self : App) -> Unit {
  self.confirm_delete.set(false)
  match self.delete_timer.val {
    Some(timer) => {
      @js.clearTimeout(timer)
      self.delete_timer.val = None
    }
    None => ()
  }
}

/// The Delete button. The first click only asks ("Confirm delete?"); a second click within
/// 3 s sends the DELETE, and the timer puts the button back to "Delete" otherwise. This is a
/// repaint instead of `window.confirm`, which jsdom cannot test and which blocks the page.
fn App::request_delete(self : App) -> Unit {
  if self.selected.get() == "" || self.deleting.get() {
    return
  }
  if self.confirm_delete.get() {
    self.delete_selected()
    return
  }
  self.reset_delete()
  self.confirm_delete.set(true)
  let timer = @js.setTimeout(fn() {
    self.confirm_delete.set(false)
    self.delete_timer.val = None
  }, 3000)
  self.delete_timer.val = Some(timer)
}

/// `DELETE /api/sessions/{id}` — stop the selected session, then forget it locally.
///
/// On `200` the row goes, the detail pane is cleared and the timeline polling is stopped
/// *before* any repaint, so no request goes out for a session that no longer exists. On
/// `404`/`409`/`501`/`403` the console's `error` sentence is shown and the list is untouched.
fn App::delete_selected(self : App) -> Unit {
  let token = self.token.get()
  let id = self.selected.get()
  if token == "" || id == "" || self.deleting.get() {
    return
  }
  self.reset_delete()
  self.deleting.set(true)
  request(
    "DELETE",
    "/api/sessions/" + encode_component(id),
    token,
    None,
    fn(status, body) {
      self.deleting.set(false)
      if status == 401 {
        self.reject_token()
        return
      }
      if status != 200 {
        self.notice.set(
          "could not delete the session (HTTP " + status.to_string() + "): " +
          api_error(body),
        )
        return
      }
      // 200: the row goes. If the person has already selected another session while the
      // DELETE was in flight, that selection and its polling are left alone.
      let kept : Array[SessionInfo] = []
      for session in self.sessions.get() {
        if session.id != id {
          kept.push(session)
        }
      }
      self.sessions.set(kept)
      if self.selected.get() == id {
        self.stop_polling()
        self.selected.set("")
        self.events.set([])
        self.detail.set("idle")
        self.meta.set(None)
        self.last_seq.val = -1
        self.polling.val = false
      }
      self.notice.set("stopped " + id)
    },
    fn(message) {
      self.deleting.set(false)
      self.notice.set("could not delete the session: " + message)
    },
  )
}

/// Repaint the whole page from the current signals.
///
/// One root effect renders the whole screen: the panes are small, and shape-changing
/// regions (the session list, the timeline) then need no separate container plumbing.
/// Focus and the draft text survive the repaint because the input's value comes from
/// `draft` and the focused element is re-focused by id afterwards.
fn App::render(self : App) -> Unit {
  let doc = @doc.document()
  let focus_id = doc.activeElement().id()
  let token = self.token.get()
  let phase = self.phase.get()
  let node = if token == "" || phase == "need-token" {
    auth_view(self)
  } else if phase == "loading" {
    loading_view()
  } else if phase == "error" {
    error_view(self)
  } else {
    main_view(self)
  }
  render_to(self.el, node)
  if focus_id != "" {
    match doc.getElementById(focus_id) {
      Some(element) => element.as_any()._call("focus", []) |> ignore
      None => ()
    }
  }
  match doc.getElementById("timeline") {
    Some(element) => element.setScrollTop(element.scrollHeight())
    None => ()
  }
}

// ---------------------------------------------------------------------------------------
// Rendering
// ---------------------------------------------------------------------------------------

///|
fn kind_class(kind : String) -> String {
  if kind == "system" ||
    kind == "model" ||
    kind == "tool" ||
    kind == "human" ||
    kind == "status" ||
    kind == "task" ||
    kind == "done" {
    kind
  } else {
    "unknown"
  }
}

///|
fn compact_cost(cost : Double) -> String {
  if cost == 0.0 {
    ""
  } else {
    "$" + cost.to_string()
  }
}

///|
fn session_rows(app : App) -> Array[DomNode] {
  let sessions = app.sessions.get()
  let selected = app.selected.get()
  let rows : Array[DomNode] = []
  if sessions.length() == 0 {
    rows.push(li(class="empty") <| [text("No sessions yet")])
  }
  for session in sessions {
    let class_name = if session.id == selected {
      "session selected"
    } else {
      "session"
    }
    let id = session.id
    rows.push(
      li(class=class_name, on=events().click(fn(_) { app.select(id) })) <|
        [
          span(class="id") <| [text(id)],
          span(class="status") <| [text(" " + session.status)],
          span(class="turns") <| [text(" " + session.turns.to_string() + " turns")],
          span(class="cost") <| [text(" " + compact_cost(session.cost_usd))],
        ],
    )
  }
  rows
}

/// The top of the session list: the New button, or the inline form it opens.
fn new_session_zone(app : App) -> DomNode {
  if app.new_open.get() {
    let creating = app.creating.get()
    let create_label = if creating {
      "Creating…"
    } else {
      "Create"
    }
    div(class="new-form") <|
      [
        textarea(
          id="new-task",
          class="new-task",
          placeholder="What should this session do?",
          on=events().input(fn(ev) {
            app.new_task.val = ev.target().as_any()._get("value").to_string()
          }),
        ) <|
          [text(app.new_task.val)],
        div(class="new-actions") <|
          [
            button(
              id="create-session",
              class="create",
              disabled=creating,
              on=events().click(fn(_) { app.create_new() }),
            ) <|
              [text(create_label)],
            button(
              id="cancel-new",
              class="cancel",
              disabled=creating,
              on=events().click(fn(_) { app.cancel_new() }),
            ) <|
              [text("Cancel")],
          ],
      ]
  } else {
    div(class="new-zone") <|
      [
        button(id="new-session", class="new", on=events().click(fn(_) { app.open_new() })) <|
          [text("New session")],
      ]
  }
}

///|
fn timeline_rows(events : Array[TimelineEvent]) -> Array[DomNode] {
  let rows : Array[DomNode] = []
  for event in events {
    rows.push(
      li(class="ev k-" + kind_class(event.kind)) <|
        [
          span(class="seq") <| [text(event.seq.to_string())],
          span(class="kind") <| [text(event.kind)],
          span(class="detail") <| [text(event.detail)],
        ],
    )
  }
  rows
}

///|
fn session_title(sessions : Array[SessionInfo], id : String) -> String {
  for session in sessions {
    if session.id == id {
      return session.id
    }
  }
  id
}

///|
fn session_task(sessions : Array[SessionInfo], id : String) -> String {
  for session in sessions {
    if session.id == id {
      return session.task
    }
  }
  ""
}

///|
fn auth_view(app : App) -> DomNode {
  div(class="auth") <|
    [
      h1() <| [text("FreeOrbit console")],
      p(class="hint") <|
        [
          text(
            "Paste the console token (ORBIT_CONSOLE_TOKEN). It is kept in this tab's " +
            "sessionStorage: never in the URL, never in localStorage.",
          ),
        ],
      div(class="row") <|
        [
          input(
            id="token-input",
            class="token-input",
            type_="password",
            placeholder="bearer token",
            value=app.token_draft.val,
            on=events().input(fn(ev) {
              app.token_draft.val = ev.target().as_any()._get("value").to_string()
            }),
          ),
          button(id="connect", class="connect", on=events().click(fn(_) { app.connect() })) <|
            [text("Connect")],
        ],
      p(id="auth-notice", class="notice") <| [text(app.notice.get())],
    ]
}

///|
fn loading_view() -> DomNode {
  div(class="auth") <|
    [
      h1() <| [text("FreeOrbit console")],
      p(class="hint") <| [text("Loading sessions…")],
    ]
}

///|
fn error_view(app : App) -> DomNode {
  div(class="auth") <|
    [
      h1() <| [text("FreeOrbit console")],
      p(id="auth-notice", class="notice") <| [text(app.notice.get())],
      div(class="row") <|
        [
          button(id="retry", class="connect", on=events().click(fn(_) { app.load_sessions() })) <|
            [text("Retry")],
          button(id="disconnect", class="stop", on=events().click(fn(_) { app.disconnect() })) <|
            [text("Use a different token")],
        ],
    ]
}

///|
fn detail_view(app : App) -> DomNode {
  let sessions = app.sessions.get()
  let selected = app.selected.get()
  let detail = app.detail.get()
  let timeline = app.events.get()
  let body : Array[DomNode] = []
  if selected == "" {
    body.push(p(class="hint") <| [text("Select a session on the left.")])
  } else {
    let confirming = app.confirm_delete.get()
    let deleting = app.deleting.get()
    let delete_label = if deleting {
      "Deleting…"
    } else if confirming {
      "Confirm delete?"
    } else {
      "Delete"
    }
    let delete_class = if confirming {
      "delete armed"
    } else {
      "delete"
    }
    body.push(
      div(class="detail-head") <|
        [
          h2() <| [text(session_title(sessions, selected))],
          button(
            id="delete-session",
            class=delete_class,
            disabled=deleting,
            on=events().click(fn(_) { app.request_delete() }),
          ) <|
            [text(delete_label)],
        ],
    )
    let task = session_task(sessions, selected)
    if task != "" {
      body.push(p(class="task") <| [text(task)])
    }
    match app.meta.get() {
      Some(meta) => {
        let state = if meta.running {
          "running"
        } else {
          meta.status
        }
        let loop_note = if meta.harness == "" {
          ""
        } else {
          " · loop " + meta.harness
        }
        body.push(
          p(class="meta") <| [
            text(
              state + " · " + meta.turns.to_string() + " turns · $" +
              meta.cost_usd.to_string() + loop_note,
            ),
          ],
        )
        if meta.summary != "" {
          body.push(p(class="summary") <| [text(meta.summary)])
        }
        // Which loop ran each delegated subtask: the choice the model made, visible instead
        // of living only in the transcript and the ledger.
        if meta.subtasks.length() > 0 {
          let rows : Array[DomNode] = []
          for task in meta.subtasks {
            let which = if task.harness == "" {
              task.kind
            } else {
              task.kind + " · " + task.harness
            }
            rows.push(
              li(class="subtask") <| [text(which + " · " + task.state)],
            )
          }
          body.push(p(class="subtasks-label") <| [text("subtasks")])
          body.push(ul(class="subtasks") <| rows)
        }
      }
      None => ()
    }
    if detail == "loading" && timeline.length() == 0 {
      body.push(p(class="hint") <| [text("Loading events…")])
    } else if detail == "error" {
      body.push(p(class="notice") <| [text("Could not load this timeline.")])
      body.push(
        button(id="retry-events", class="connect", on=events().click(fn(_) { app.load_events() })) <|
          [text("Retry")],
      )
    } else if timeline.length() == 0 {
      body.push(p(class="hint") <| [text("No events yet.")])
    }
    let rows = timeline_rows(timeline)
    body.push(ul(id="timeline") <| rows)
  }
  div(id="detail-body", class="pane") <| body
}

///|
fn main_view(app : App) -> DomNode {
  let sessions = app.sessions.get()
  let selected = app.selected.get()
  let no_selection = selected == ""
  div(class="app") <|
    [
      section(class="list") <|
        [
          h1() <| [text("Sessions")],
          new_session_zone(app),
          ul(id="sessions") <| session_rows(app),
          span(class="hint") <|
            [text(sessions.length().to_string() + " total")],
          button(id="disconnect", class="link", on=events().click(fn(_) { app.disconnect() })) <|
            [text("Use a different token")],
        ],
      section(class="detail-host") <|
        [
          detail_view(app),
          div(class="say") <|
            [
              input(
                id="say-input",
                class="say-input",
                placeholder="say something to this session",
                value=app.draft.val,
                disabled=no_selection,
                on=events().input(fn(ev) {
                  app.draft.val = ev.target().as_any()._get("value").to_string()
                }),
              ),
              button(
                id="send",
                class="send",
                disabled=no_selection,
                on=events().click(fn(_) { app.send() }),
              ) <|
                [text("Send")],
              button(
                id="stop",
                class="stop",
                disabled=no_selection,
                on=events().click(fn(_) { app.stop_session() }),
              ) <|
                [text("Stop")],
            ],
          p(id="notice", class="notice") <| [text(app.notice.get())],
        ],
    ]
}

///|
fn main {
  let doc = @doc.document()
  match doc.getElementById("app") {
    Some(el) => {
      let restored = read_token()
      let app : App = {
        el,
        token: signal(restored),
        phase: signal(if restored == "" {
          "need-token"
        } else {
          "loading"
        }),
        sessions: signal([]),
        selected: signal(""),
        events: signal([]),
        detail: signal("idle"),
        meta: signal(None),
        notice: signal(""),
        new_open: signal(false),
        new_task: Ref(""),
        creating: signal(false),
        confirm_delete: signal(false),
        deleting: signal(false),
        delete_timer: Ref(None),
        token_draft: Ref(restored),
        draft: Ref(""),
        last_seq: Ref(-1),
        poll: Ref(None),
        polling: Ref(false),
      }
      let _ = effect(fn() { app.render() })
      // A token kept by this tab was restored above: load without asking again.
      if restored != "" {
        app.load_sessions()
      }
    }
    None => println("console: no #app element")
  }
}
