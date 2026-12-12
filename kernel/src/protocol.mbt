// The agent logic. It is an ordinary MoonBit library so it can be unit-tested without
// a component, and the generated package is a thin ABI shim over it.
//
// Nothing here trusts the model. The reply is parsed into typed values, validated and
// compiled into one canonical action; every rejection is a typed reason the loop feeds
// back to the model, never something the driver has to guess about.

const MAX_SHELL : Int = 8192
const MAX_COMMANDS : Int = 8
const MAX_STOP_ON : Int = 256
const MAX_SUMMARY : Int = 4096
const TIMEOUT_DEFAULT : Int = 120
const TIMEOUT_MIN : Int = 1
const TIMEOUT_MAX : Int = 86400

fn obj_field(j : Json, k : String) -> Json? {
  if j is Object(obj) {
    obj.get(k)
  } else {
    None
  }
}

fn field_str(j : Json, k : String) -> String? {
  match obj_field(j, k) {
    Some(v) => if v is String(s) { Some(s) } else { None }
    None => None
  }
}

fn field_int(j : Json, k : String) -> Int? {
  match obj_field(j, k) {
    Some(v) => if v is Number(n, ..) { Some(n.to_int()) } else { None }
    None => None
  }
}

fn field_bool(j : Json, k : String) -> Bool? {
  match obj_field(j, k) {
    Some(v) =>
      if v is True {
        Some(true)
      } else if v is False {
        Some(false)
      } else {
        None
      }
    None => None
  }
}

fn parse_json(s : String) -> Json? {
  try {
    Some(@json.parse(s))
  } catch {
    _ => None
  }
}

/// One JSON object out of typed fields, so escaping stays the JSON library's job.
fn emit(fields : Map[String, Json]) -> String {
  Json::object(fields).stringify()
}

fn emit_error(kind : String, detail : String) -> String {
  let m : Map[String, Json] = Map::Map([])
  m.set("v", Json::number(1.0))
  m.set("action", Json::string("retry"))
  m.set("reason", Json::string(kind + ": " + detail))
  emit(m)
}

fn emit_done(summary : String) -> String {
  let m : Map[String, Json] = Map::Map([])
  m.set("v", Json::number(1.0))
  m.set("action", Json::string("done"))
  m.set("summary", Json::string(summary))
  emit(m)
}

/// One command out of a batch action, canonicalised.
fn emit_command(shell : String, timeout_s : Int, background : Bool) -> Json {
  let c : Map[String, Json] = Map::Map([])
  c.set("shell", Json::string(shell))
  c.set("timeout_s", Json::number(timeout_s.to_double()))
  if background {
    c.set("background", Json::boolean(true))
  }
  Json::object(c)
}

/// Batch form for `execute-many`: several commands in one turn, run concurrently.
fn emit_exec_many(
  commands : Array[String],
  timeouts : Array[Int],
  backgrounds : Array[Bool],
) -> String {
  let arr : Array[Json] = []
  for i in 0..<commands.length() {
    arr.push(emit_command(commands[i], timeouts[i], backgrounds[i]))
  }
  let m : Map[String, Json] = Map::Map([])
  m.set("v", Json::number(1.0))
  m.set("action", Json::string("exec"))
  m.set("commands", Json::array(arr))
  emit(m)
}

fn emit_exec(
  shell : String,
  timeout_s : Int,
  background : Bool,
  stop_on : String?,
) -> String {
  let m : Map[String, Json] = Map::Map([])
  m.set("v", Json::number(1.0))
  m.set("action", Json::string("exec"))
  m.set("shell", Json::string(shell))
  m.set("timeout_s", Json::number(timeout_s.to_double()))
  if background {
    m.set("background", Json::boolean(true))
  }
  if stop_on is Some(pattern) {
    m.set("stop_on", Json::string(pattern))
  }
  emit(m)
}

/// Canonical form of background work: a shell command or a sub-agent, behind one action.
fn emit_task(
  op : String,
  id : Int?,
  kind : String?,
  spec : String?,
  timeout_s : Int?,
  workdir : String?,
  harness : String?,
) -> String {
  let m : Map[String, Json] = Map::Map([])
  m.set("v", Json::number(1.0))
  m.set("action", Json::string("task"))
  m.set("op", Json::string(op))
  if id is Some(i) {
    m.set("id", Json::number(i.to_double()))
  }
  if kind is Some(k) {
    m.set("kind", Json::string(k))
  }
  if spec is Some(v) {
    m.set("spec", Json::string(v))
  }
  if timeout_s is Some(t) {
    m.set("timeout_s", Json::number(t.to_double()))
  }
  if workdir is Some(w) {
    m.set("workdir", Json::string(w))
  }
  if harness is Some(h) {
    m.set("harness", Json::string(h))
  }
  emit(m)
}

fn clamp_timeout(raw : Int?) -> Int {
  match raw {
    Some(t) =>
      if t < TIMEOUT_MIN {
        TIMEOUT_DEFAULT
      } else if t > TIMEOUT_MAX {
        TIMEOUT_MAX
      } else {
        t
      }
    None => TIMEOUT_DEFAULT
  }
}

/// Validate a batch and canonicalise it, or reject the whole turn with a typed reason.
fn compile_batch(list : Array[Json]) -> String {
  let n = list.length()
  if n == 0 {
    return emit_error("empty-batch", "commands was empty; use action done or one shell")
  }
  if n > MAX_COMMANDS {
    return emit_error(
      "too-many-commands",
      "at most \{MAX_COMMANDS} commands per turn, got \{n}",
    )
  }
  let shells : Array[String] = []
  let timeouts : Array[Int] = []
  let backgrounds : Array[Bool] = []
  for i in 0..<n {
    let c = list[i]
    let shell = match field_str(c, "shell") {
      Some(s) => s
      None => return emit_error("missing-shell", "command \{i} has no shell")
    }
    if shell.length() == 0 {
      return emit_error("empty-shell", "command \{i} had an empty shell")
    }
    if shell.length() > MAX_SHELL {
      return emit_error(
        "shell-too-long",
        "command \{i} is longer than \{MAX_SHELL} characters",
      )
    }
    shells.push(shell)
    timeouts.push(clamp_timeout(field_int(c, "timeout_s")))
    backgrounds.push(field_bool(c, "background") == Some(true))
  }
  emit_exec_many(shells, timeouts, backgrounds)
}

/// Compile the model's envelope into the canonical action for this turn.
pub fn step(turn : Int, ctx_tokens : Int, ctx_limit : Int, reply : String) -> String {
  if turn <= 0 {
    return emit_error("bad-turn", "the turn number must be positive")
  }
  if reply.length() == 0 {
    return emit_error("empty-reply", "reply with one JSON object as the protocol describes")
  }
  let env = match parse_json(reply) {
    Some(j) => j
    None =>
      return emit_error(
        "not-json",
        "the reply was not a JSON object; reply with exactly one JSON object and no other text",
      )
  }
  let action = match field_str(env, "action") {
    Some(a) => a
    None => return emit_error("missing-action", "the reply had no action field")
  }
  if action == "done" {
    let summary = match field_str(env, "summary") {
      Some(s) => s
      None => return emit_error("missing-summary", "a done reply needs a summary field")
    }
    if summary.length() == 0 {
      return emit_error("empty-summary", "a done reply needs a non-empty summary")
    }
    if summary.length() > MAX_SUMMARY {
      return emit_error("summary-too-long", "the summary is longer than \{MAX_SUMMARY} characters")
    }
    return emit_done(summary)
  }
  // Background work: one action, two kinds. `job` and `subagent` are the old names and stay
  // accepted so nothing written against them breaks; the canonical form is `task`.
  if action == "task" || action == "job" || action == "subagent" {
    let op = match field_str(env, "op") {
      Some(o) => o
      None => return emit_error("missing-op", "a task reply needs an op field")
    }
    // `job` only ever meant a shell command; `subagent` only ever meant an agent.
    let default_kind = if action == "subagent" {
      "agent"
    } else {
      "shell"
    }
    if op == "all" {
      return emit_task("all", None, None, None, None, None, None)
    }
    if op == "spawn" {
      let kind = match field_str(env, "kind") {
        Some(k) => k
        None => default_kind
      }
      if kind != "shell" && kind != "agent" {
        return emit_error("bad-kind", "kind must be shell or agent, got: " + kind)
      }
      // The old names called the payload `shell` (job) or `task` (subagent).
      let spec = match field_str(env, "spec") {
        Some(v) => v
        None =>
          match field_str(env, if kind == "agent" { "task" } else { "shell" }) {
            Some(v) => v
            None =>
              return emit_error(
                "missing-spec",
                "a spawn needs the command (shell) or the task text (agent)",
              )
          }
      }
      if spec.length() == 0 {
        return emit_error("empty-spec", "the task payload was empty")
      }
      if spec.length() > MAX_SHELL {
        return emit_error("spec-too-long", "the task payload is too long")
      }
      let workdir = match field_str(env, "workdir") {
        Some(w) =>
          if w.length() > MAX_SHELL {
            return emit_error("workdir-too-long", "the workdir path is too long")
          } else if w.length() == 0 {
            None
          } else {
            Some(w)
          }
        None => None
      }
      let timeout = if kind == "shell" {
        Some(clamp_timeout(field_int(env, "timeout_s")))
      } else {
        None
      }
      // The harness is carried through untouched; whether it is required (agent) or refused
      // (shell) is a semantic check the guest makes, where the offered set is known.
      let harness = match field_str(env, "harness") {
        Some(h) => if h.length() == 0 { None } else { Some(h) }
        None => None
      }
      return emit_task("spawn", None, Some(kind), Some(spec), timeout, workdir, harness)
    }
    if op == "poll" || op == "wait" || op == "cancel" {
      let id = match field_int(env, "id") {
        Some(i) => i
        None => return emit_error("missing-task-id", "a task reply needs an integer id")
      }
      if id < 0 {
        return emit_error("bad-task-id", "the task id must not be negative")
      }
      let timeout = if op == "wait" {
        Some(clamp_timeout(field_int(env, "timeout_s")))
      } else {
        None
      }
      return emit_task(op, Some(id), None, None, timeout, None, None)
    }
    return emit_error(
      "bad-op",
      "task op must be spawn, poll, wait, cancel or all, got: " + op,
    )
  }
  if action != "exec" {
    return emit_error(
      "unknown-action",
      "action must be exec, job, subagent or done, got: " + action,
    )
  }
  // Batch form: several independent commands in one turn, run concurrently by the host.
  match obj_field(env, "commands") {
    Some(v) =>
      return match v {
        Array(list) => compile_batch(list)
        _ =>
          emit_error(
            "bad-commands",
            "commands must be a list of {shell, timeout_s} objects",
          )
      }
    None => ()
  }
  let shell = match field_str(env, "shell") {
    Some(s) => s
    None => return emit_error("missing-shell", "an exec reply needs a shell field")
  }
  if shell.length() == 0 {
    return emit_error("empty-shell", "the shell command was empty")
  }
  if shell.length() > MAX_SHELL {
    return emit_error("shell-too-long", "the shell command is longer than \{MAX_SHELL} characters")
  }
  let stop_on = match field_str(env, "stop_on") {
    Some(pattern) =>
      if pattern.length() > MAX_STOP_ON {
        return emit_error(
          "stop-on-too-long",
          "stop_on is longer than \{MAX_STOP_ON} characters",
        )
      } else if pattern.length() == 0 {
        None
      } else {
        Some(pattern)
      }
    None => None
  }
  // `background: true` on a single exec is sugar for a shell task; the guest only ever sees
  // the one canonical action.
  if field_bool(env, "background") == Some(true) {
    return emit_task(
      "spawn",
      None,
      Some("shell"),
      Some(shell),
      Some(clamp_timeout(field_int(env, "timeout_s"))),
      None,
      None,
    )
  }
  emit_exec(
    shell,
    clamp_timeout(field_int(env, "timeout_s")),
    false,
    stop_on,
  )
}

pub fn version_line() -> String {
  "freeorbit-kernel 0.15.1 (component model, wasi-preview2)"
}
