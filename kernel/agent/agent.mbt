// The agent brain: the loop lives here, in the guest.
//
// Freehand's rule survives intact — the model decides strategy, time and memory. What
// changed is who holds the loop: the guest does, and the host supplies only the
// capabilities a component cannot have (a process, the model connection, the disk).
// Every capability is a typed import, so the boundary is checked by the toolchain.

/// Append one provider-neutral message.
fn message(role : String, content : String) -> Json {
  let m : Map[String, Json] = Map::Map([])
  m.set("role", Json::string(role))
  m.set("content", Json::string(content))
  Json::object(m)
}

fn messages_json(msgs : Array[Json]) -> String {
  Json::array(msgs).stringify()
}

fn parse_messages(s : String) -> Array[Json] {
  if s.length() == 0 {
    return []
  }
  let parsed = try {
    @json.parse(s)
  } catch {
    _ => return []
  }
  if parsed is Array(a) {
    a
  } else {
    []
  }
}

fn field(j : Json, key : String) -> Json? {
  if j is Object(obj) {
    obj.get(key)
  } else {
    None
  }
}

fn string_field(j : Json, key : String) -> String? {
  match field(j, key) {
    Some(v) => if v is String(s) { Some(s) } else { None }
    None => None
  }
}

fn int_field(j : Json, key : String) -> Int? {
  match field(j, key) {
    Some(v) => if v is Number(n, ..) { Some(n.to_int()) } else { None }
    None => None
  }
}

/// The kernel's advice on how much history to keep, if it gave any.
fn keep_field(j : Json) -> Int {
  match field(j, "memory") {
    Some(mem) =>
      match int_field(mem, "keep") {
        Some(k) => k
        None => 0
      }
    None => 0
  }
}

/// Keep the system message and the most recent `keep` messages: the guest's own memory
/// policy, applied because the kernel read the meter, not because a timer fired.
fn trim(msgs : Array[Json], keep : Int) -> Array[Json] {
  if keep <= 0 || msgs.length() <= keep + 1 {
    return msgs
  }
  let out : Array[Json] = []
  out.push(msgs[0])
  let start = msgs.length() - keep
  for i in start..<msgs.length() {
    out.push(msgs[i])
  }
  out
}

fn persist(msgs : Array[Json]) -> Result[Unit, String] {
  @memory.write(messages_json(msgs))
}

/// The whole agent: replay the transcript from memory, then loop until the task is done.
pub async fn run(task : String, _background_group : @async-core.TaskGroup[Unit]) -> Result[String, String] {
  let cfg = @config.current()
  let max_turns = cfg.max_turns.to_int()
  let ctx_limit = cfg.context_limit.to_int()
  let max_cost_micros = cfg.max_cost_micros.to_int64()
  let mut msgs = parse_messages(@memory.read())
  if msgs.length() == 0 {
    msgs.push(message("system", @protocol.system_prompt()))
  }
  msgs.push(message("user", task))

  let mut turn = 0
  while turn < max_turns {
    turn = turn + 1
    let payload = messages_json(msgs)
    let reply = match @llm.complete(payload) {
      Ok(r) => r
      Err(e) => return Err("the model call failed: " + e)
    }
    // The meter is the host's accounting of what this run has really spent. The guest
    // reads it and decides; the host never tells it what to do about the number.
    let spent = @meter.current()
    if max_cost_micros > 0 && spent.cost_micros.to_int64() >= max_cost_micros {
      return Err(
        "stopped: spend reached the budget (" + spent.cost_micros.to_string() + " micros)",
      )
    }
    let ctx_tokens = if spent.input_tokens.to_int() > 0 {
      spent.input_tokens.to_int()
    } else {
      payload.length() / 4
    }
    let compiled = @protocol.step(turn, ctx_tokens, ctx_limit, reply)
    let parsed_action = try {
      @json.parse(compiled)
    } catch {
      _ => return Err("the kernel returned an action that is not JSON")
    }
    let action = parsed_action
    let kind = match string_field(action, "action") {
      Some(k) => k
      None => return Err("the kernel returned an action with no kind")
    }
    if kind == "done" {
      let summary = match string_field(action, "summary") {
        Some(s) => s
        None => ""
      }
      match persist(msgs) {
        Ok(_) => ()
        Err(e) => return Err("could not persist the transcript: " + e)
      }
      return Ok(summary)
    }
    if kind == "exec" {
      msgs.push(message("assistant", reply))
      // Batch form: run them together and put every result in one turn.
      let batch = field(action, "commands")
      if batch is Some(v) {
        match v {
          Array(list) => {
            let commands : Array[@executor.Command] = []
            for item in list {
              let shell = match string_field(item, "shell") {
                Some(x) => x
                None => ""
              }
              let timeout_s = match int_field(item, "timeout_s") {
                Some(t) => t
                None => 120
              }
              commands.push({ shell: shell, timeout_s: timeout_s.reinterpret_as_uint() })
            }
            let results = @executor.execute_many(commands)
            let mut note = ""
            for i in 0..<results.length() {
              let body = match results[i] {
                Ok(res) => res.output + "\n[exit " + res.exit_code.to_string() + "]"
                Err(e) => "[harness] this command could not run: " + e
              }
              note = note + "$ " + commands[i].shell + "\n" + body + "\n"
            }
            msgs.push(message("user", note))
          }
          _ => msgs.push(message("user", "[harness] malformed batch; one command per turn"))
        }
      } else {
        let shell = match string_field(action, "shell") {
          Some(s) => s
          None => return Err("the kernel returned an exec action with no shell")
        }
        let timeout_s = match int_field(action, "timeout_s") {
          Some(t) => t
          None => 120
        }
        let tool_note = match @executor.execute(shell, timeout_s.reinterpret_as_uint()) {
          Ok(res) =>
            res.output + "\n[exit " + res.exit_code.to_string() + "]"
          Err(e) => "[harness] the command could not run: " + e
        }
        msgs.push(message("user", tool_note))
      }
    } else {
      let reason = match string_field(action, "reason") {
        Some(r) => r
        None => "rejected"
      }
      msgs.push(message("user", "[harness] the step was rejected — " + reason))
    }
    let keep = keep_field(action)
    if keep > 0 {
      msgs = trim(msgs, keep)
    }
    match persist(msgs) {
      Ok(_) => ()
      Err(e) => return Err("could not persist the transcript: " + e)
    }
  }
  Err("stopped after " + max_turns.to_string() + " turns without finishing")
}

/// The model-facing specification, so the host can print it without a second component.
pub fn system_prompt() -> String {
  @protocol.system_prompt()
}

///|
pub fn version_line() -> String {
  @protocol.version_line()
}
