// The `minimal` harness: the loop with no extra policy. This is what a run loads as the
// component it was started with, and the only harness a deployment without
// `LIMES_HARNESSES` offers.
//
// Everything that makes it a harness lives here rather than in the loop, so that adding a
// second one is a new entry package and not a branch in shared code.

fn profile() -> @loop.Profile {
  { name: "minimal", prompt_suffix: "", checkpoint_every: 0 }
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
