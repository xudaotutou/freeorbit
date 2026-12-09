/// The generated package holds the component ABI; the loop lives in freeorbit/kernel/agent
/// so it stays ordinary, testable MoonBit.

///|
pub async fn run(
  task : String,
  background_group : @async-core.TaskGroup[Unit],
) -> Result[String, String] {
  @agent.run(task, background_group)
}
