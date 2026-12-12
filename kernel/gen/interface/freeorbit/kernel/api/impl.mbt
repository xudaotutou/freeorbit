/// The generated package holds the component ABI; the agent logic lives in freeorbit/kernel/src
/// so it stays an ordinary, unit-testable MoonBit library.

///|
pub fn step(turn : UInt, ctx_tokens : UInt, ctx_limit : UInt, reply : String) -> String {
  @protocol.step(turn.reinterpret_as_int(), ctx_tokens.reinterpret_as_int(),
    ctx_limit.reinterpret_as_int(), reply)
}

///|
pub fn prompt() -> String {
  // The fixture always describes the full surface: it exists to exercise the protocol.
  @protocol.system_prompt(true, [])
}

///|
pub fn version() -> String {
  @protocol.version_line()
}
