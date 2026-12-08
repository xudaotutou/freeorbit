/// The generated package holds the component ABI; the loop lives in freeorbit/kernel/agent
/// so it stays ordinary, testable MoonBit.

///|
pub fn run(task : String) -> Result[String, String] {
  @agent.run(task)
}
