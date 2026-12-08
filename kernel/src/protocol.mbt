// The wire protocol between the driver and the kernel. Everything crossing this
// boundary is parsed into typed values and validated here, so the driver never has
// to trust, splice or re-parse model text.

const MAX_SHELL : Int = 8192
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

fn parse_json(s : String) -> Json? {
  try {
    Some(@json.parse(s))
  } catch {
    _ => None
  }
}

/// One JSON object out of typed fields, so escaping is the JSON library's job.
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

fn emit_exec(shell : String, timeout_s : Int, keep : Int) -> String {
  let m : Map[String, Json] = Map::Map([])
  m.set("v", Json::number(1.0))
  m.set("action", Json::string("exec"))
  m.set("shell", Json::string(shell))
  m.set("timeout_s", Json::number(timeout_s.to_double()))
  if keep > 0 {
    let mem : Map[String, Json] = Map::Map([])
    mem.set("keep", Json::number(keep.to_double()))
    m.set("memory", Json::object(mem))
  }
  emit(m)
}

/// How many messages to keep, given how full the context is. A pure function of the
/// meter: the kernel advises, the driver applies, and no fixed threshold decides for
/// the model in advance.
fn memory_keep(ctx_tokens : Int, ctx_limit : Int) -> Int {
  if ctx_limit <= 0 || ctx_tokens <= 0 {
    return 0
  }
  let pct = ctx_tokens * 100 / ctx_limit
  if pct >= 90 {
    12
  } else if pct >= 75 {
    24
  } else {
    0
  }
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

/// Compile the model's envelope into the canonical action the driver executes.
/// Every rejection is a typed reason fed back to the model, never a driver guess.
pub fn step(request_json : String) -> String {
  let outer = match parse_json(request_json) {
    Some(j) => j
    None => return emit_error("bad-request", "the step request was not valid JSON")
  }
  let ctx_tokens = match field_int(outer, "ctx_tokens") {
    Some(n) => n
    None => 0
  }
  let ctx_limit = match field_int(outer, "ctx_limit") {
    Some(n) => n
    None => 0
  }
  let reply = match field_str(outer, "reply") {
    Some(s) => s
    None => return emit_error("bad-request", "the step request had no reply field")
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
  let keep = memory_keep(ctx_tokens, ctx_limit)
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
  if action != "exec" {
    return emit_error("unknown-action", "action must be exec or done, got: " + action)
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
  emit_exec(shell, clamp_timeout(field_int(env, "timeout_s")), keep)
}

pub fn version_line() -> String {
  "freeorbit-kernel 0.1.0 (wasi-preview1, no custom host imports)"
}
