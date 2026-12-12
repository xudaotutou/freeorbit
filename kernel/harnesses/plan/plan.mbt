// The `plan` harness: the same loop, a different policy.
//
// It differs in exactly two ways, and both are visible to the model: the description asks
// for a short numbered plan before acting, and every third turn the observation carries one
// line asking where the run is. The protocol, the budget, the memory policy, the human
// channel and the task lifecycle are the shared loop's — a harness is a policy, not a
// second runtime.

fn profile() -> @loop.Profile {
  {
    name: "plan",
    prompt_suffix:
      "You are running under the plan harness. Before your first command, reply with a short numbered plan as ordinary text (no JSON) — one line per step, and what would show each step is done. Then execute it one step per turn, and check the evidence before you call a step finished. The status line still reports your spend; keep the plan short enough that it is cheaper than the exploration it replaces.",
    checkpoint_every: 3,
  }
}

///|
pub async fn run(
  task : String,
  background_group : @async-core.TaskGroup[Unit],
) -> Result[String, String] {
  @loop.run(task, background_group, profile())
}

///|
pub fn system_prompt() -> String {
  @loop.system_prompt(profile())
}

///|
pub fn version_line() -> String {
  @loop.version_line()
}
