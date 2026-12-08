// The kernel talks to the outside world with standard WASI preview1 primitives only:
// argv in, stdout out. Stock wasmtime provides these and nothing custom.

#unsafe_skip_stub_check
#borrow(argc, argv_buf_size)
extern "wasm" fn args_sizes_get(argc : FixedArray[Byte], argv_buf_size : FixedArray[Byte]) -> Int = "wasi_snapshot_preview1" "args_sizes_get"

#unsafe_skip_stub_check
#borrow(argv, argv_buf)
extern "wasm" fn args_get(argv : FixedArray[Byte], argv_buf : FixedArray[Byte]) -> Int = "wasi_snapshot_preview1" "args_get"

/// Little-endian u32 out of a WASI out-parameter buffer.
fn rd32(b : FixedArray[Byte], off : Int) -> Int {
  b[off].to_int() | (b[off + 1].to_int() << 8) | (b[off + 2].to_int() << 16) |
  (b[off + 3].to_int() << 24)
}

/// The process arguments, read through WASI args_get. The kernel takes its whole
/// input this way, which keeps it free of custom host imports.
pub fn wasi_args() -> Array[String] {
  let argc_b : FixedArray[Byte] = FixedArray::make(4, b'\x00')
  let size_b : FixedArray[Byte] = FixedArray::make(4, b'\x00')
  if args_sizes_get(argc_b, size_b) != 0 {
    return []
  }
  let argc = rd32(argc_b, 0)
  let n = rd32(size_b, 0)
  if n <= 0 || argc <= 0 {
    return []
  }
  let ptrs : FixedArray[Byte] = FixedArray::make(argc * 4 + 4, b'\x00')
  let buf : FixedArray[Byte] = FixedArray::make(n + 1, b'\x00')
  if args_get(ptrs, buf) != 0 {
    return []
  }
  let out : Array[String] = []
  let mut start = 0
  for i in 0..<n {
    if buf[i] == b'\x00' {
      let mut s = ""
      for j in start..<i {
        s = s + buf[j].to_int().to_char().unwrap().to_string()
      }
      out.push(s)
      start = i + 1
    }
  }
  out
}
