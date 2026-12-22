# AxIom Tauri example

- Backend (`src-tauri/src/main.rs`) constructs the runtime, registers a Rust tool (`rust_echo`), a frontend-filled host tool (`echo`), and a no-key bridge provider script. The bridge script is dispatched while the single consumer task forwards events (no second subscription).
- Commands forward JSON events through `tauri::ipc::Channel` and validate window ownership for submit/cancel/complete/export/delete.
- Frontend uses `invoke`/`Channel` from `@tauri-apps/api/core`, installs the channel callback before subscribing, uses camelCase command arguments, and keeps payload fields snake_case.
- Subagent children are bound to the same window; the host subscribes the child channel after `subagent.started` and the parent stream never mirrors child events.
- `npm run smoke` builds the frontend with Vite, builds the Tauri app with Cargo, runs it with `AXIOM_SMOKE=1`, drives a Rust tool + frontend tool fill + child stream, and exits through the example-only `demo_exit` command with a 20s timeout.
