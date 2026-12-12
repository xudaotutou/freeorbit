# Vendored: MoonBit's async runtime

This directory is not our code. It is the async runtime that MoonBit ships and that the
component needs for `async func` imports and exports; the build copies it in (see
`make bindings`), so it lives here rather than being fetched at build time.

- **Origin**: the MoonBit core / `async-core` package, © 2025 International Digital Economy
  Academy.
- **Licence**: Apache License 2.0 — see [LICENSE](LICENSE). The per-file headers are kept as
  they were; do not remove them. This licence is compatible with the Apache-2.0 licence the
  rest of the repository uses; this directory keeps its own LICENSE and per-file headers, as
  `NOTICE` records.
- **Do not edit** these files by hand: `make bindings` regenerates the generated packages
  around this runtime, and a local change would be lost or would diverge from the toolchain's
  expectations.

The rest of Limes is Apache-2.0 (see the repository `LICENSE` and `NOTICE`).
