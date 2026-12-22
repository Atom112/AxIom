# Embedding AxIom

AxIom runs inside the host process. The host owns credentials, tools, UI, and lifecycle; AxIom owns the
model loop, streaming events, cancellation, subagents, and persistence hooks. All entry points obey the
same frozen v1 wire types (see `docs/adr/0001-v1.md`).

## 1. C ABI and C++ (Qt)

Build and install the SDK:

```sh
cmake -S . -B build/sdk -G Ninja -DCMAKE_BUILD_TYPE=Release -DAXIOM_BUILD_QT=OFF
cmake --build build/sdk
ctest --test-dir build/sdk -R '^(c_|cpp_)' --no-tests=error --output-on-failure
cmake --install build/sdk --prefix build/install
```

Consume it from an external CMake project:

```cmake
find_package(AxIom CONFIG REQUIRED) # add COMPONENTS Qt when linking AxIom::qt
add_executable(host host.cpp)
target_link_libraries(host PRIVATE AxIom::cpp) # or AxIom::cpp_static for static linking
```

```cpp
#include "axiom/axiom.hpp"
#include <cstdio>

int main() {
    auto created = axiom::Runtime::create("{}");
    if (!created.is_ok()) { std::fprintf(stderr, "%s\n", created.error.c_str()); return 1; }
    axiom::Runtime runtime = std::move(*created);
    if (!runtime.register_provider_bridge("{\"id\":\"script\"}").is_ok()) return 2;
    if (!runtime.register_tool(R"({"name":"echo","description":"Echo","parameters":{"type":"object","properties":{"text":{"type":"string"}},"required":["text"]}})").is_ok()) return 3;
    auto sid = runtime.create_session(R"({"profile":{"provider_id":"script","model":"fixture","tools":["echo"]}})");
    if (!sid.is_ok()) return 4;
    axiom::Session session = *runtime.session(*sid);
    auto stream = session.subscribe(0);
    if (!stream.is_ok()) return 5;
    auto turn = session.submit(R"({"text":"echo me"})");
    if (!turn.is_ok()) return 6;

    // Event pump: close the stream before releasing runtime ownership (EventStream does this in RAII).
    for (;;) {
        auto batch = stream->poll(250);
        if (batch.code == 1) continue;              // timeout; no error
        if (!batch.is_ok()) break;                  // closed/shutdown
        // Parse *batch with the host JSON library, handle provider.request by calling
        // runtime.provider_emit/provider_complete, and tool.invocation_requested by calling
        // runtime.complete_tool(invocation_id, tool_output_json).
        break; // illustrative
    }
    // Destroy order: stream.close() (or scope end) -> runtime.shutdown() -> runtime destructor.
    return 0;
}
```

`Result<T>` carries `{int32_t code, std::string error, std::optional<T> value}`; poll timeout is
`code == 1` with no value and no error. `Runtime`, `EventStream` are move-only; `Session` holds shared
runtime ownership and does not delete the server-side session when destroyed. Error strings are copied
from the TLS last-error immediately after each failing call.

For Qt, link `AxIom::qt` (`find_package(AxIom CONFIG REQUIRED COMPONENTS Qt)`), construct
`AxiomClient(std::unique_ptr<axiom::Runtime>)`, call `registerHandler` for tools, `subscribe(session)`,
connect `event`/`toolRequested`, and call `shutdown()`; wait for `closed()` before destroying the client.
The Qt adapter polls each stream in its own `QThread` every 250 ms, converts batches through
`Qt::QueuedConnection`, runs handlers on a dedicated `QThreadPool`, and never blocks or joins on the GUI
thread.

## 2. Electron / Node

```sh
npm --prefix bindings/axiom-napi ci
npm --prefix bindings/axiom-napi run build
npm --prefix bindings/axiom-napi test
npm --prefix bindings/axiom-napi run pack:platform
npm --prefix examples/electron ci
npm --prefix examples/electron run smoke
```

```js
const { AgentRuntime } = require('axiom-agent-node'); // or @axiom/agent when scope is verified

const runtime = new AgentRuntime({});
await runtime.registerProviderBridge({ id: 'script' });
await runtime.registerTool(
  { name: 'echo', description: 'Echo', parameters: { type: 'object', properties: { text: { type: 'string' } }, required: ['text'] } },
  async (args, ctx) => args.text, // runs on the JS thread through a bounded TSFN; errors become ToolOutput failures
);
const session = await runtime.createSession({
  profile: { provider_id: 'script', model: 'fixture', tools: ['echo'] },
});
const iterator = session.events(); // AsyncIterable; one next in flight; batches fetched on demand
const turnId = await session.submit({ text: 'echo me' });
for await (const event of iterator) {
  if (event.type === 'provider.request') {
    const id = event.data.request_id;
    // emit StreamChunk objects; if providerEmit rejects with message provider_queue_full, yield and resend
    await runtime.providerEmit(id, { type: 'text_delta', delta: 'hello' });
    await runtime.providerEmit(id, { type: 'finish', reason: 'stop' });
    await runtime.providerComplete(id);
  }
  if (event.type === 'turn.completed') break; // break calls iterator.return() and releases the cursor
}
const messages = await session.exportMessages();
await session.delete?.(); // optional: await runtime.deleteSession(session.id)
await runtime.shutdown();
```

In Electron, load `axiom-agent-node` only in the main process. Preload uses `contextBridge` to expose
only submit/cancel/subscribe/unsubscribe callbacks; keep `sandbox: true`, `contextIsolation: true`, and
`nodeIntegration: false`. Forward only events for sessions owned by that window, stop pumps and revoke
pending invocations on window destroy, and unpack `.node` from asar. `examples/electron` demonstrates a
sandboxed main/preload/renderer split, a tool handler, a subagent child stream, cancellation, and a
hidden-window smoke test.

## 3. Tauri v2

`crates/axiom-tauri` compiles without the optional `tauri` feature (no WebView dependency). Enable
`features = ["tauri"]` to get the commands `axiom_create`, `axiom_submit`, `axiom_subscribe`,
`axiom_unsubscribe`, `axiom_cancel`, `axiom_complete_tool`, `axiom_export_messages`, and `axiom_delete`.

```rust
use axiom_tauri::AgentState;
use std::sync::Arc;

let runtime = axiom_runtime::Runtime::new(axiom_core::config::RuntimeConfig::default())?;
// Register tools/providers in backend code only; never accept credentials or arbitrary config from the frontend.
let state = AgentState::new(runtime);
tauri::Builder::default()
    .manage(state)
    .invoke_handler(tauri::generate_handler![
        axiom_tauri::axiom_create, axiom_tauri::axiom_submit, axiom_tauri::axiom_subscribe,
        axiom_tauri::axiom_unsubscribe, axiom_tauri::axiom_cancel, axiom_tauri::axiom_complete_tool,
        axiom_tauri::axiom_export_messages, axiom_tauri::axiom_delete,
    ])
    .run(tauri::generate_context!())?;
```

Frontend (`@tauri-apps/api/core`):

```js
import { invoke, Channel } from '@tauri-apps/api/core';
const sessionId = await invoke('axiom_create', { config });
const channel = new Channel();
channel.onmessage = async (events) => { // install callback before subscribing
  for (const event of events) {
    if (event.type === 'tool.invocation_requested') {
      await invoke('axiom_complete_tool', { invocationId: event.data.invocation_id, output: { is_error: false, result: 'ok' } });
    }
    if (event.type === 'subagent.started') {
      const childId = event.data.child_session_id;
      await invoke('axiom_subscribe', { sessionId: childId, afterSeq: 0, channel: newChildChannel });
    }
  }
};
await invoke('axiom_subscribe', { sessionId, afterSeq: 0, channel });
await invoke('axiom_submit', { sessionId, input: { text: 'hello' } });
```

Rust command parameters are camelCase from JS, while JSON payload fields stay snake_case per schema v1.
Child sessions are bound to the parent window; the parent stream only reports child start/finish. Commands
validate window ownership for submit/cancel/complete/export/delete. Stop subscription tasks and cancel
active turns on window destroy (`AgentState::cleanup_window`), and call `shutdown()` on exit.
`examples/tauri` runs a real WebView smoke with a Rust tool, a frontend tool fill, and a child stream.

## Destruction checklist

1. Stop submitting and cancel active turns you want to drain to terminal events.
2. Close/unsubscribe every event stream (releases the single consumer cursor).
3. Call `runtime.shutdown()` (idempotent; wakes poll/backpressure waiters and reaps the manager thread).
4. Drop runtime/session/stream wrappers. Never race close/free with an in-flight poll on the same handle.
