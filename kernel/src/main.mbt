fn main {
  let args = wasi_args()
  if args.length() < 2 {
    println(emit_error("missing-mode", "usage: orbit-kernel <prompt|step|version> [request-json]"))
    return
  }
  let mode = args[1]
  if mode == "prompt" {
    println(system_prompt())
    return
  }
  if mode == "version" {
    println(version_line())
    return
  }
  if mode == "step" {
    let req = if args.length() > 2 {
      args[2]
    } else {
      ""
    }
    println(step(req))
    return
  }
  println(emit_error("unknown-mode", "mode must be prompt, step or version, got: " + mode))
}
