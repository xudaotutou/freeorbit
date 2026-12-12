/// The generated package holds the component ABI; the loop lives in freeorbit/kernel/loop and
/// this harness is the policy freeorbit/kernel/harnesses/plan adds to it.

///|
pub async fn run(
  task : String,
  background_group : @async-core.TaskGroup[Unit],
) -> Result[String, String] {
  @plan.run(task, background_group)
}

///|
pub async fn prompt(_background_group : @async-core.TaskGroup[Unit]) -> String {
  @plan.system_prompt()
}

///|
pub async fn version(_background_group : @async-core.TaskGroup[Unit]) -> String {
  @plan.version_line()
}
