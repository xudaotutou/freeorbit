// The loop: one implementation, two entry packages (see kernel/agent and
// kernel/harnesses/plan). A profile is the only thing that differs between them, and it is
// policy the operator loaded, not policy the host imposes.
//
// The agent brain: the loop lives here, in the guest.
//
// Freehand's rule survives intact — the model decides strategy, time and memory. What
// changed is who holds the loop: the guest does, and the host supplies only the
// capabilities a component cannot have (a process, the model connection, the disk).
// Every capability is a typed import, so the boundary is checked by the toolchain.

/// What makes one harness different from another: the words it adds to the model-facing
/// description, and whether it asks the model to re-state its plan on a cadence.
///
/// Both are deliberately small. A harness that rewrote the protocol or quietly changed the
/// budget would not be a different loop but a different runtime.
pub(all) struct Profile {
  name : String
  /// Appended to the standard capability notice, after a blank line.
  prompt_suffix : String
  /// Every N turns, add one line asking the model to say where it is. 0 = never.
  checkpoint_every : Int
}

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

/// Parse a transcript, distinguishing "nothing usable" (missing or malformed) from "an
/// empty array", which is a deliberate clear and must be honoured.
fn parse_messages_opt(s : String) -> Array[Json]? {
  if s.length() == 0 {
    return None
  }
  let parsed = try {
    @json.parse(s)
  } catch {
    _ => return None
  }
  if parsed is Array(a) {
    Some(a)
  } else {
    None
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

fn bool_field(j : Json, key : String) -> Bool? {
  match field(j, key) {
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

/// Lines a person wrote while the run was going. The guest is single-threaded and the
/// background coroutine only appends (never awaits mid-write), so a plain array is safe.
let human_queue : Array[String] = []

/// Move anything the human said into the transcript. Returns how many messages arrived.
fn drain_human(msgs : Array[Json]) -> Int {
  let mut taken = 0
  while human_queue.length() > 0 {
    let line = human_queue.remove(0)
    msgs.push(message("user", "[human] " + line))
    taken = taken + 1
  }
  taken
}

/// Adopt what is on disk, if it is usable. A cleared transcript is honoured, but the
/// runtime description goes back in: without it the model no longer knows how this
/// harness works, which is a worse outcome than "clearing did not fully clear".
fn adopt(current : Array[Json], profile : Profile) -> (Array[Json], Bool) {
  match parse_messages_opt(@memory.read()) {
    None => (current, false)
    Some(a) =>
      if a.length() == 0 {
        let fresh : Array[Json] = []
        fresh.push(message("system", system_prompt(profile)))
        (fresh, true)
      } else {
        (a, false)
      }
  }
}

/// The model-facing description for this harness: the shared capability notice plus this
/// profile's own words, so a loaded loop always describes what it actually does.
pub fn system_prompt(profile : Profile) -> String {
  let base = @protocol.system_prompt(
    @config.current().subagents,
    harness_pairs(@config.current().harnesses),
  )
  if profile.prompt_suffix.length() == 0 {
    base
  } else {
    base + "\n\n" + profile.prompt_suffix
  }
}

/// The whole agent: replay the transcript from memory, then loop until the task is done.
pub async fn run(
  task : String,
  _background_group : @async-core.TaskGroup[Unit],
  profile : Profile,
) -> Result[String, String] {
  let cfg = @config.current()
  let max_turns = cfg.max_turns.to_int()
  let ctx_limit = cfg.context_limit.to_int()
  let max_cost_micros = cfg.max_cost_micros.to_int64()
  let mut msgs = parse_messages(@memory.read())
  if msgs.length() == 0 {
    msgs.push(message("system", system_prompt(profile)))
  }
  msgs.push(message("user", task))

  match persist(msgs) {
    Ok(_) => ()
    Err(e) => return Err("could not persist the transcript: " + e)
  }

  // One coroutine parks on the host waiting for the human; the loop below only reads the
  // queue. This is what the async ABI is for here: waiting costs no thread and no guest time.
  _background_group.spawn_bg(async fn() {
    while true {
      match @control.recv(2) {
        Some(line) => human_queue.push(line)
        None => ()
      }
    }
  })

  let mut turn = 0
  // A context overflow is fixable once: drop the oldest turns and try again. Any further
  // overflow is a real failure, so the loop cannot spin.
  let mut trimmed_once = false
  while turn < max_turns {
    turn = turn + 1
    // The transcript is the source of truth, not this variable: the model may have edited
    // the file with a shell command, and those edits must be what it sees next turn.
    let (adopted, cleared) = adopt(msgs, profile)
    msgs = adopted
    let from_human = drain_human(msgs)
    let mut cleared_note = ""
    if cleared {
      cleared_note = "[harness] your transcript was empty, so the runtime description was re-added at the top.\n"
    }
    let payload = messages_json(msgs)
    let reply = match @llm.complete(payload) {
      Ok(r) => r
      Err(e) =>
        if e.has_prefix("truncated:") || e.has_prefix("tool-call:") {
          // The model's answer was unusable, but that is information it can act on.
          msgs.push(message("user", "[harness] " + e))
          match persist(msgs) {
            Ok(_) => ()
            Err(err) => return Err("could not persist the transcript: " + err)
          }
          continue
        } else if e.has_prefix("context-overflow:") && !trimmed_once {
          trimmed_once = true
          msgs = trim(msgs, 8)
          msgs.push(
            message(
              "user",
              "[harness] the context was too long for this model; the oldest messages were dropped. Continue from here.",
            ),
          )
          match persist(msgs) {
            Ok(_) => ()
            Err(err) => return Err("could not persist the transcript: " + err)
          }
          continue
        } else {
          return Err("the model call failed: " + e)
        }
    }
    // The meter is the host's accounting of what this run has really spent. The guest
    // reads it and decides; the host never tells it what to do about the number.
    let spent = @meter.current()
    if max_cost_micros > 0 && spent.cost_micros.to_int64() >= max_cost_micros {
      return Err(
        "stopped: spend reached the budget (" + spent.cost_micros.to_string() + " micros)",
      )
    }
    // The window is measured against what we just sent, not against everything this
    // session has ever sent: summing the calls would inflate the reading every turn and
    // make the model prune a context that is still small.
    let ctx_tokens = if spent.last_input_tokens.to_int() > 0 {
      spent.last_input_tokens.to_int()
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
      // A human message that arrived during this last turn would otherwise be dropped by
      // the exit: it is in the transcript now, so take one more turn to answer it.
      if drain_human(msgs) > 0 {
        match persist(msgs) {
          Ok(_) => ()
          Err(e) => return Err("could not persist the transcript: " + e)
        }
        continue
      }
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
    // Everything the harness has to say about this turn is collected first, then appended
    // after the transcript has been re-read: the model may have edited the file with a
    // shell command, and its edit must not be overwritten by our in-memory copy.
    let mut note = ""
    if kind == "task" {
      msgs.push(message("assistant", reply))
      let op = match string_field(action, "op") {
        Some(o) => o
        None => ""
      }
      note = if op == "all" {
        let items = @tasks.all()
        if items.length() == 0 {
          "[harness] no background tasks in this session"
        } else {
          let mut text = ""
          for item in items {
            text = text + "#" + item.id.to_string() + " " + task_state_text(item.state) + " at " + item.at + "\n"
          }
          text
        }
      } else if op == "spawn" {
        let kind_text = match string_field(action, "kind") {
          Some(k) => k
          None => "shell"
        }
        // A sub-agent is a second model loop. When this run does not allow them, refuse here
        // rather than relying on the host, and never leak the switch's name to the model.
        if kind_text == "agent" && !@config.current().subagents {
          "[harness] sub-agents are not available in this session"
        } else if kind_text == "agent" || kind_text == "shell" {
          spawn_task(action, kind_text)
        } else {
          "[harness] task kind must be shell or agent, got: " + kind_text
        }
      } else {
        let id = match int_field(action, "id") {
          Some(i) => i
          None => -1
        }
        if id < 0 {
          "[harness] a task reply needs an integer id"
        } else if op == "wait" {
          let timeout_s = match int_field(action, "timeout_s") {
            Some(t) => t
            None => 120
          }
          match @tasks.wait(id.reinterpret_as_uint(), timeout_s.reinterpret_as_uint()) {
            Ok(state) => "task " + id.to_string() + " " + task_state_text(state)
            Err(e) => "[harness] " + e
          }
        } else if op == "poll" {
          match @tasks.poll(id.reinterpret_as_uint()) {
            Ok(state) => "task " + id.to_string() + " " + task_state_text(state)
            Err(e) => "[harness] " + e
          }
        } else if op == "cancel" {
          match @tasks.cancel(id.reinterpret_as_uint()) {
            Ok(state) => "task " + id.to_string() + " " + task_state_text(state)
            Err(e) => "[harness] " + e
          }
        } else {
          "[harness] unknown task op"
        }
      }
    } else if kind == "exec" {
      msgs.push(message("assistant", reply))
      match persist(msgs) {
        Ok(_) => ()
        Err(e) => return Err("could not persist the transcript: " + e)
      }
      // Batch form: run them together and put every result in one turn.
      let batch = field(action, "commands")
      if batch is Some(v) {
        match v {
          Array(list) => {
            let commands : Array[@executor.Command] = []
            let backgrounds : Array[Bool] = []
            let shells : Array[String] = []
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
              shells.push(shell)
              backgrounds.push(bool_field(item, "background") == Some(true))
            }
            let any_bg = backgrounds.contains(true)
            let any_fg = backgrounds.contains(false)
            if any_bg && any_fg {
              note = "[harness] a batch is either all background or all foreground; send two replies instead"
            } else if any_bg {
              // Every command becomes its own shell task; the turn ends with the handles.
              for i in 0..<commands.length() {
                let started = match @tasks.spawn(
                  @tasks.TaskKind::Shell,
                  commands[i].shell,
                  Some(commands[i].timeout_s),
                  None,
                  None,
                ) {
                  Ok(task) => "[task " + task.id.to_string() + "] at " + task.at
                  Err(e) => "[harness] could not start the task: " + e
                }
                note = note + "$ " + shells[i] + " &\n" + started + "\n"
              }
            } else {
              let results = @executor.execute_many(commands)
              for i in 0..<results.length() {
                let body = match results[i] {
                  Ok(res) => res.output + "\n[exit " + res.exit_code.to_string() + "]"
                  Err(e) => "[harness] this command could not run: " + e
                }
                note = note + "$ " + commands[i].shell + "\n" + body + "\n"
              }
            }
          }
          _ => note = "[harness] malformed batch; one command per turn"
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
        let stop_on = match string_field(action, "stop_on") {
          Some(pattern) => pattern
          None => ""
        }
        note = if stop_on.length() > 0 {
          match @executor.execute_until(
            shell,
            timeout_s.reinterpret_as_uint(),
            stop_on,
          ) {
            Ok(res) =>
              res.output + "\n[exit " + res.exit_code.to_string() + "]"
            Err(e) => "[harness] the command could not run: " + e
          }
        } else {
          match @executor.execute(shell, timeout_s.reinterpret_as_uint()) {
            Ok(res) =>
              res.output + "\n[exit " + res.exit_code.to_string() + "]"
            Err(e) => "[harness] the command could not run: " + e
          }
        }
      }
    } else {
      let reason = match string_field(action, "reason") {
        Some(r) => r
        None => "rejected"
      }
      note = "[harness] the step was rejected — " + reason
    }
    // Pick up whatever the model changed while its command ran; the file wins.
    let (edited, cleared_after) = adopt(msgs, profile)
    msgs = edited
    if cleared_after {
      cleared_note = "[harness] your transcript was empty, so the runtime description was re-added at the top.\n"
    }
    // One observation, carrying the status footer the prompt promises.
    let spent_now = @meter.current()
    let footer = status_line(turn, msgs, ctx_tokens, ctx_limit, spent_now)
    let mut checkpoint = ""
    if profile.checkpoint_every > 0 && turn % profile.checkpoint_every == 0 {
      checkpoint = "\n[" + profile.name + "] checkpoint: say which step you are on and what the next one is, if that is still useful.\n"
    }
    msgs.push(message("user", cleared_note + note + "\n" + footer + checkpoint))
    match persist(msgs) {
      Ok(_) => ()
      Err(e) => return Err("could not persist the transcript: " + e)
    }
  }
  Err("stopped after " + max_turns.to_string() + " turns without finishing")
}

/// Format a token count the way a human skims it: 18.4k, 1.2M.
fn human_tokens(n : Int) -> String {
  if n >= 1000000 {
    (n / 1000000).to_string() + "." + ((n / 100000) % 10).to_string() + "M"
  } else if n >= 1000 {
    (n / 1000).to_string() + "." + ((n / 100) % 10).to_string() + "k"
  } else {
    n.to_string()
  }
}

/// Wall time as m/s or h/m, so the model can tell "this took a while" at a glance.
fn human_duration(ms : Int64) -> String {
  let secs = (ms / 1000L).to_int()
  if secs >= 3600 {
    (secs / 3600).to_string() + "h" + ((secs % 3600) / 60).to_string() + "m"
  } else if secs >= 60 {
    (secs / 60).to_string() + "m" + (secs % 60).to_string() + "s"
  } else {
    secs.to_string() + "s"
  }
}

/// The one-line status footer: what the model has spent and where it stands.
///
/// Freehand's A3 gives the model a meter instead of rules; a meter the model cannot read is
/// not a meter. This line is appended to every observation.
fn status_line(
  turn : Int,
  msgs : Array[Json],
  ctx_tokens : Int,
  ctx_limit : Int,
  usage : @meter.Usage,
) -> String {
  let in_tokens = usage.input_tokens.to_int()
  let out_tokens = usage.output_tokens.to_int()
  let cost = usage.cost_micros.to_int64().to_double() / 1000000.0
  let cost_text = if cost >= 0.01 {
    cost.to_string()
  } else {
    "\{cost}"
  }
  let mut line = "[turn " + turn.to_string()
  line = line + " | " + msgs.length().to_string() + " msgs"
  line = line + " | ctx " + human_tokens(ctx_tokens) + "/" + human_tokens(ctx_limit)
  line = line + " | " + human_tokens(in_tokens) + " in / " + human_tokens(out_tokens) + " out"
  line = line + " | $" + cost_text
  line = line + " | " + human_duration(usage.elapsed_ms.to_int64()) + "]"
  line
}

/// One line a model can read: what happened to a task handle.
fn task_state_text(state : @tasks.TaskState) -> String {
  match state {
    Running => "running"
    Done(result) =>
      match result.exit_code {
        Some(code) => "exited with code " + code.to_string() + "; log " + result.output
        None => "finished: " + result.output
      }
    Cancelled => "cancelled"
    Failed(reason) => "failed: " + reason
  }
}

/// Start background work from a task reply, and return the line the model reads.
async fn spawn_task(action : Json, kind_text : String) -> String {
  let spec = match string_field(action, "spec") {
    Some(v) => v
    None => ""
  }
  let timeout_s = match int_field(action, "timeout_s") {
    Some(t) => Some(t.reinterpret_as_uint())
    None => None
  }
  let workdir = match string_field(action, "workdir") {
    Some(w) => Some(w)
    None => None
  }
  let harness = match string_field(action, "harness") {
    Some(h) => if h.length() == 0 { None } else { Some(h) }
    None => None
  }
  // A shell task has no loop of its own; an agent task has to name one this run offers.
  let offered = @config.current().harnesses
  if kind_text == "shell" && harness is Some(_) {
    return "[harness] a shell task has no harness of its own; drop the field"
  }
  if kind_text == "agent" {
    match harness {
      Some(name) => {
        let mut known = false
        for h in offered {
          if h.name == name {
            known = true
          }
        }
        if !known {
          return "[harness] unknown harness \"" + name + "\"; this run offers: " + harness_names(offered)
        }
      }
      None => return "[harness] an agent task needs a \"harness\""
    }
  }
  match @tasks.spawn(task_kind_of(kind_text), spec, timeout_s, workdir, harness) {
    Ok(task) =>
      "[task " + task.id.to_string() + "] " + task_state_text(task.state) + "; at " + task.at
    Err(e) => "[harness] could not start the task: " + e
  }
}

/// The (name, hint) pairs the prompt renders; keeps the prompt library free of the
/// interface package.
fn harness_pairs(offered : Array[@config.Harness]) -> Array[(String, String)] {
  let pairs : Array[(String, String)] = []
  for h in offered {
    pairs.push((h.name, h.hint))
  }
  pairs
}

fn harness_names(offered : Array[@config.Harness]) -> String {
  let mut names = ""
  for i in 0..<offered.length() {
    if i > 0 {
      names = names + ", "
    }
    names = names + offered[i].name
  }
  names
}

fn task_kind_of(text : String) -> @tasks.TaskKind {
  if text == "agent" {
    @tasks.TaskKind::Agent
  } else {
    @tasks.TaskKind::Shell
  }
}



///|
pub fn version_line() -> String {
  @protocol.version_line()
}
