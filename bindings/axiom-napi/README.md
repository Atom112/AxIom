# @axiom-native/agent

Node.js and Electron bindings for the AxIom embedded agent runtime (direct Rust runtime dependency via
napi-rs; no C ABI, no JSON double-serialization across the binding boundary).

- Load the native addon only in the Electron main process; expose callbacks through a sandboxed preload.
- `events()` returns an `AsyncIterable` that pulls at most one batch (<=64 events) per `next()`; only one
  `next` may be in flight; `return()`/shutdown releases the cursor.
- `registerTool(spec, handler)` dispatches async handlers once through a bounded ThreadsafeFunction and
  converts thrown errors to sanitized failed `ToolOutput`s. `registerHostTool(spec)` is the manual path
  where the host replies with `completeTool`.
- Native errors are thrown as `Error` objects with a stable `code` (`invalid_argument`, `not_found`, ...).
- Name preflight and scope ownership: see `release/names.json`; the local fallback package family is
  `@axiom-native/agent` until `@axiom` scope authorization is verified.
