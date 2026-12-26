# Embedding AxIom

AxIom runs inside the host process. The host owns credentials, tools, UI, storage, and lifecycle; AxIom
owns the model loop, streaming events, cancellation, subagents, and persistence hooks. Every entry point
obeys the same v2 wire types and event contract: see
[`schema/config.v2.json`](../schema/config.v2.json), [`schema/events.v2.json`](../schema/events.v2.json),
and [`crates/axiom-capi/ABI.md`](../crates/axiom-capi/ABI.md). The frozen v1 schema files
(`schema/config.v1.json`, `schema/events.v1.json`) remain packaged for reference; text-only input and
providers keep working unchanged.

## Entry points

Every binding exposes the same runtime. The rows are languages; GUI frameworks (Electron,
Tauri, Qt) are integration kits built on top of them, and CLI hosts are plain processes
driving the language binding directly.

| Language | Binding | Recipes in this guide |
|---|---|---|
| Rust | `axiom_runtime::Runtime`, `Session`, `EventStream`, `ControlledSession` | [Quickstart](#quickstart-built-in-providers-and-handler-tools), [Rust embedding](#rust-embedding) (bridge, for tests), [CLI hosts](#cli-hosts), [Controlled sessions](#controlled-sessions-approvals-and-outcome-style-runs), [Qt kit](#qt6-c-kit) |
| TypeScript / JavaScript | npm `@axiom-native/agent`: `AgentRuntime`, `Session`, `ControlledSession`, async event iterators | [Quickstart](#quickstart-built-in-providers-and-handler-tools), [Node and TypeScript](#node-and-typescript) (Node CLI recipe), [Electron kit](#electron-node-typescript-kit), [Tauri kit](#tauri-v2-rust-kit) |
| C++17 | `axiom::Runtime`, `axiom::Session`, `axiom::EventStream`, `axiom::Result<T>` over the C ABI | [C ABI and C++](#c-abi-and-c) (headless), [Qt kit](#qt6-c-kit) |
| C ABI | `axiom_runtime_create`, `axiom_session_*`, `axiom_stream_*`, `axiom_tool_*`, `axiom_hook_*`, `axiom_action_*`, `axiom_provider_*` | [C ABI and C++](#c-abi-and-c); any language via FFI, including the Qt kit |

## Quickstart: built-in providers and handler tools

The main path for real hosts: configure a built-in provider (OpenAI-compatible or Anthropic) with an
API key in `RuntimeConfig.providers`, register tools as handler-style callbacks, then pump events.
No bridge, no host-tool backfill — the snippets below are complete.

Rust:

```rust
use axiom_core::{AgentProfile, ProviderConfig, RuntimeConfig, SessionConfig, TurnInput};
use axiom_core::event::EventKind;
use axiom_runtime::Runtime;

#[tokio::main]
async fn main() -> axiom_core::Result<()> {
    let runtime = Runtime::new(RuntimeConfig {
        providers: vec![ProviderConfig {
            id: "openai".into(),
            kind: axiom_core::ProviderKind::OpenAiCompatible,
            api_key: std::env::var("OPENAI_API_KEY").expect("key"),
            base_url: None,
            headers: Default::default(),
            preserve_thinking: None,
        }],
        ..Default::default()
    })?;
    runtime.register_tool(std::sync::Arc::new(EchoTool))?; // impl axiom_core::Tool: spec() + call(args, ctx)

    let profile = AgentProfile::new("openai", "gpt-4o-mini");
    let session = runtime.session(runtime.create_session(SessionConfig {
        profile,
        initial_messages: Vec::new(),
    })?)?;
    let mut stream = session.subscribe(0)?;
    session.submit(TurnInput { text: "Hi".into(), images: Vec::new() })?;

    while let Ok(batch) = stream.next_batch().await {
        for event in &batch {
            match &event.kind {
                EventKind::TextDelta(d) => print!("{}", d.delta),
                EventKind::TurnCompleted(_) | EventKind::TurnFailed(_) | EventKind::TurnCancelled(_) => {
                    runtime.shutdown()?;
                    return Ok(());
                }
                _ => {}
            }
        }
    }
    Ok(())
}
```

Node (handler tools dispatch themselves; no `tool.invocation_requested` round-trip):

```js
const { AgentRuntime } = require('@axiom-native/agent');
const runtime = new AgentRuntime({
  providers: [{
    id: 'openai', kind: 'openai-compatible', api_key: process.env.OPENAI_API_KEY,
  }],
});
await runtime.registerTool(
  { name: 'echo', description: 'Echo', parameters: { type: 'object', properties: { text: { type: 'string' } } } },
  async (args) => args.text,
);
const session = await runtime.createSession({
  profile: { provider_id: 'openai', model: 'gpt-4o-mini', tools: ['echo'] },
});
const turnId = await session.submit({ text: 'Hi' });
for await (const event of session.events()) {
  if (event.type === 'text.delta') process.stdout.write(event.data.delta);
  if (event.type === 'turn.completed' || event.type === 'turn.failed' || event.type === 'turn.cancelled') break;
}
await runtime.shutdown();
```

The [bridge-provider](#rust-embedding) and [host-tool](#node-and-typescript) recipes below are
*alternatives* used by the repo's own examples (they need no network or key) and by hosts that
implement custom protocols or frontends that execute tools in a renderer. For approvals and
outcome-style runs on top of this happy path, see [Controlled sessions](#controlled-sessions-approvals-and-outcome-style-runs).

## Rust embedding

The runtime is constructed directly from `axiom_runtime`; `Runtime` owns its own Tokio worker pool on
a manager thread, so hosts use the async runtime only for their own event pump. This snippet drives a
**no-key bridge provider** — the path the repo's own examples and contract tests use because it needs
no network or credential. Real hosts configure built-in providers in `RuntimeConfig.providers`
(see [Quickstart](#quickstart-built-in-providers-and-handler-tools)) or register native providers
with `Runtime::register_provider`.

```rust
use axiom_core::{
    AgentProfile, BridgeConfig, EventKind, FinishReason, RuntimeConfig, SessionConfig, StreamChunk,
    ToolOutput, ToolSpec, TurnInput, Usage,
};
use axiom_runtime::Runtime;

#[tokio::main]
async fn main() -> axiom_core::Result<()> {
    let runtime = Runtime::new(RuntimeConfig::default())?;
    runtime.register_provider_bridge(BridgeConfig { id: "script".into() })?;
    runtime.register_host_tool(ToolSpec {
        name: "echo".into(),
        description: "Echo the provided text".into(),
        parameters: serde_json::json!({
            "type": "object",
            "properties": { "text": { "type": "string" } },
            "required": ["text"]
        }),
    })?;

    let mut profile = AgentProfile::new("script", "fixture");
    profile.tools = Some(vec!["echo".into()]);
    // Optional: set profile.context_budget for request trimming (see below).
    let session_id = runtime.create_session(SessionConfig {
        profile,
        initial_messages: Vec::new(),
    })?;
    let session = runtime.session(session_id)?;
    let mut stream = session.subscribe(0)?;
    let _turn_id = session.submit(TurnInput { text: "echo me".into(), images: Vec::new() })?;

    while let Ok(batch) = stream.next_batch().await {
        for event in batch {
            match &event.kind {
                EventKind::ProviderRequest(data) => {
                    let request_id = data.request_id;
                    runtime.provider_emit(
                        request_id,
                        StreamChunk::TextDelta { delta: "AxIom".into() },
                    )?;
                    runtime.provider_emit(
                        request_id,
                        StreamChunk::Usage {
                            usage: Usage { input_tokens: 1, output_tokens: 1 },
                        },
                    )?;
                    runtime.provider_emit(
                        request_id,
                        StreamChunk::Finish { reason: FinishReason::Stop },
                    )?;
                    runtime.provider_complete(request_id, None)?;
                }
                EventKind::ToolInvocationRequested(data) => {
                    runtime.complete_tool(
                        data.invocation_id,
                        ToolOutput::success(serde_json::json!("ok")),
                    )?;
                }
                EventKind::TurnCompleted(_)
                | EventKind::TurnFailed(_)
                | EventKind::TurnCancelled(_) => {
                    runtime.shutdown()?;
                    return Ok(());
                }
                _ => {}
            }
        }
    }
    runtime.shutdown()?;
    Ok(())
}
```

The optional `AgentProfile.context_budget: { max_input_tokens }` field (part of the profile JSON on
every binding) trims the oldest complete committed turns from requests only; see
[sessions-and-events.md](sessions-and-events.md).

## Controlled sessions (approvals and outcome-style runs)

All three primary bindings offer a *controlled session*: a wrapper that owns the session's single
event subscription, answers approvals in one place, auto-subscribes subagent child streams, and
resolves `run(input)` with the terminal outcome (`completed` / `failed` / `cancelled`) instead of
requiring the host to watch for terminal events.

**Rust** — `runtime.controlled_session(config, options)` returns a `ControlledSession`:

```rust
use axiom_runtime::{ControlOptions, Runtime, TurnOutcome};
use axiom_runtime::host::{ActionRisk, ApprovalDecision, ApprovalHandler, ApprovalRequest};

struct AskUser;
#[async_trait::async_trait]
impl ApprovalHandler for AskUser {
    async fn approve(&self, request: ApprovalRequest) -> axiom_core::Result<ApprovalDecision> {
        Ok(if user_approves(&request) { ApprovalDecision::Allow } else { ApprovalDecision::Deny })
    }
}

let options = ControlOptions { auto_allow: vec![ActionRisk::Read], approval: Some(std::sync::Arc::new(AskUser)) };
let session = runtime.controlled_session(session_config, options)?;
session.register_rust_action(echo_tool, "Echo", ActionRisk::Write)?; // gated by the handler
session.on_event(|event| render(event)); // own stream + auto-pumped child streams
match session.run(TurnInput { text: "go".into(), images: Vec::new() }).await? {
    TurnOutcome::Completed { final_message, .. } => render(final_message.text()),
    TurnOutcome::Failed { error } => show(error),
    TurnOutcome::Cancelled => {}
}
session.close().await?; // stops pumps, cancels pending runs, clears approval metadata
```

- Actions are Rust tools plus approval metadata (`register_rust_action`) or host-tool specs plus
  metadata (`register_action`, filled via `tool.invocation_requested` like any host tool). Risks in
  `auto_allow` (default `[Read]`) run without asking; a gated call with no handler or a handler
  error is denied with `permission_denied` / `denied by user`, and the turn continues.
- `run()` resolves exactly once per turn (outcomes recorded before the waiter registered are
  returned, not lost). `close()` settles pending runs with `Cancelled`; the wrapper's approval hook
  stays registered on the runtime (turn hooks cannot be unregistered) but denies once closed, so
  keep the wrapper alive while its actions are in use. The underlying session keeps its committed
  history and remains usable through plain `Runtime`/`Session` calls.

**Node** — `runtime.createControlledSession(config, options)` (same shape as the Rust wrapper;
the approval handler is `options.approval: async (request) => boolean` and actions register with
`session.registerAction({ name, title?, description, risk?, parameters, execute })` where `execute`
is an async handler with `ctx.progress(delta)` and `ctx.signal: AbortSignal`):

- The action `execute` handler runs on the JS thread; a thrown error becomes a failed `ToolOutput`.
- Controlled sessions share ONE runtime-owned `on_tool_call` approval hook per `AgentRuntime`
  (registered with `auto_allow: []` on the first controlled session, unregistered when the last
  one closes), so an action invocation emits a single `hook.request` regardless of how many
  controlled sessions the runtime hosts. The controlled session that owns the turn's session
  stream answers and applies its own `autoAllow` before consulting its `approval` handler.
- Subagent child sessions are pumped automatically; child `tool.invocation_requested` events reach
  the same action registry and approval handler. `cancelInvocation(invocationId)` cancels one
  action while the turn continues, and the handler's `signal` fires.

```js
const session = await runtime.createControlledSession(
  { profile: { provider_id: 'openai', model: 'gpt-4o-mini', tools: ['write_note'] } },
  { approval: async (request) => askUserInUi(request), autoAllow: ['read'] },
);
session.onEvent((event) => renderEvent(event));
const outcome = await session.run({ text: 'save my note' }); // {status: 'completed'|'failed'|'cancelled', ...}
await session.close();
```

**Tauri** — the same conveniences are commands over `AgentState` (all window-scoped; see the
[Tauri kit](#tauri-v2-rust-kit) for the full list):

- `axiom_run(sessionId, input)` resolves with the same outcome JSON as Node (`{status:
  'completed'|'failed'|'cancelled', reason, final_message, usage}` / `{status: 'failed', error}`);
  it settles with `{status: 'cancelled'}` when the session is deleted or the window cleaned up.
- `axiom_ensure_approval_hook()` registers (idempotently) the single shared approval hook.
  `axiom_register_action({action})` / `axiom_unregister_action(name)` register host tools plus
  approval metadata. `axiom_set_auto_allow(risks)` sets the auto-allowed risks (default
  `['read']`).
- `axiom_set_approval_channel(onApproval)` installs a `Channel` receiving the approval
  `hook.request` events; the frontend answers with the existing `axiom_hook_respond`. Without a
  channel, gated calls that are not auto-allowed are denied `permission_denied` / `approval
  required` and the turn continues. The backend auto-answers auto-allowed risks itself.
- Rust-side, `AgentState::set_child_sink_factory` opts into automatic child-session subscription:
  the factory receives `(window, parent_session, child_session)` and returns the sink for the
  child's events (child events never mirror into the parent stream — frozen decision #11).

## CLI hosts

A CLI host is the simplest embedding: one process, stdin/stdout, no GUI framework. The runtime owns
its Tokio worker pool on a manager thread, so a CLI main thread drives it directly — the Rust binding
through the synchronous `EventStream::poll` (a condition-variable wait, no host async runtime) and
the Node binding through the `session.events()` async iterator. Two runnable examples ship in the
repository:

- [examples/cli/](../examples/cli/) — Rust CLI: clap flags, bridge-scripted model, `[y/N]` tool
  approval on stdin, Ctrl+C cancellation. Run with
  `cargo run --manifest-path examples/cli/Cargo.toml -- --turn "回显 AxIom"`.
- [examples/node-cli/](../examples/node-cli/) — Node CLI (plain ESM, no framework): same flow over
  the npm package. Run with `npm --prefix examples/node-cli install && npm --prefix examples/node-cli start`.

The three patterns every CLI agent needs, as implemented by both examples:

**Sync-pull event loop (Rust).** Submit, then poll in a loop; the 50 ms timeout keeps Ctrl+C
responsive between batches:

```rust
let turn_id = session.submit(TurnInput { text, images: Vec::new() })?;
loop {
    let Some(batch) = stream.poll(Duration::from_millis(50))? else { continue };
    for event in batch {
        match &event.kind {
            EventKind::TextDelta(d) => print!("{}", d.delta),
            EventKind::ProviderRequest(d) => { /* answer the bridge */ }
            EventKind::ToolInvocationRequested(d) => { /* prompt, then complete_tool */ }
            EventKind::TurnCompleted(_) | EventKind::TurnFailed(_) | EventKind::TurnCancelled(_) => break,
            _ => {}
        }
    }
}
```

**Human-in-the-loop approval.** Register the tool as a host tool; on `tool.invocation_requested`,
print the call, read stdin, and backfill through the manual-completion API — denial returns a
`permission_denied` tool result and the turn continues so the model can adjust:

```rust
println!("tool request: {} {}", data.tool_name, data.arguments);
let output = if approved {
    ToolOutput::success(data.arguments.get("text").cloned().unwrap_or_default())
} else {
    ToolOutput::failure(ErrorCode::PermissionDenied, "denied by user")
};
runtime.complete_tool(data.invocation_id, output)?;
```

```js
console.log(`tool request: ${event.data.tool_name} ${JSON.stringify(event.data.arguments)}`);
const answer = await question('approve? [y/N] '); // node:readline
const output = approved
  ? { is_error: false, result: event.data.arguments.text }
  : { is_error: true, error: { code: 'permission_denied', message: 'denied by user' } };
await runtime.completeTool(event.data.invocation_id, output);
```

**Signal cancellation.** Install a Ctrl+C handler that calls `session.cancel(turn_id)` (the `ctrlc`
crate on the Rust side, `process.on('SIGINT', ...)` in Node); the turn drains to its single
terminal event — the contract guarantees exactly one `turn.completed`, `turn.failed`, or
`turn.cancelled` per accepted turn — and the loop resumes. A backfill racing the cancellation
legitimately observes `not_found`; treat it as success and let the terminal event decide. Both
examples also expose `--cancel-after-ms <n>`/`--cancel-after-ms=<n>`, which cancels the turn from a
timer while an approval is pending so the drain can be asserted without a keyboard (CI-friendly).

## Node and TypeScript

Build and test the binding:

```sh
npm --prefix bindings/axiom-napi ci
npm --prefix bindings/axiom-napi run build
npm --prefix bindings/axiom-napi test
npm --prefix bindings/axiom-napi run pack:platform
npm --prefix examples/electron ci
npm --prefix examples/electron run smoke
```

(The Electron example is the GUI recipe for this binding; see [GUI integration kits](#gui-integration-kits).
For the headless recipe see [CLI hosts](#cli-hosts).)

Node API (illustrative provider bridge loop):

```js
const { AgentRuntime } = require('@axiom-native/agent'); // or '@axiom/agent' when scope is verified

const runtime = new AgentRuntime({});
await runtime.registerProviderBridge({ id: 'script' });
await runtime.registerTool(
  {
    name: 'echo',
    description: 'Echo',
    parameters: {
      type: 'object',
      properties: { text: { type: 'string' } },
      required: ['text'],
    },
  },
  async (args, ctx) => args.text, // dispatches on the JS thread; thrown errors become failed ToolOutput
);
const session = await runtime.createSession({
  profile: { provider_id: 'script', model: 'fixture', tools: ['echo'] },
});

const events = session.events(); // AsyncIterable; only one next() may be in flight
const turnId = await session.submit({ text: 'echo me' });
for await (const event of events) {
  if (event.type === 'provider.request') {
    const id = event.data.request_id;
    // providerEmit throws an Error with code/message; on message 'provider_queue_full',
    // yield (e.g. await setTimeout), then resend the same chunk.
    await runtime.providerEmit(id, { type: 'text_delta', delta: 'hello' });
    await runtime.providerEmit(id, { type: 'usage', usage: { input_tokens: 1, output_tokens: 1 } });
    await runtime.providerEmit(id, { type: 'finish', reason: 'stop' });
    await runtime.providerComplete(id);
  }
  if (event.type === 'tool.invocation_requested') {
    // Manual host-tool path registered with registerHostTool(spec):
    await runtime.completeTool(event.data.invocation_id, { is_error: false, result: 'ok' });
  }
  if (event.type === 'turn.completed' || event.type === 'turn.failed' || event.type === 'turn.cancelled') {
    break; // breaking calls iterator.return() and releases the consumer cursor
  }
}
const messages = await session.exportMessages();
await runtime.deleteSession(session.id); // Session has no delete method; delete by ID on the runtime
await runtime.shutdown();
```

`Session` exposes `id`, `submit`, `cancel`, `cancelInvocation(invocationId)`, `events(afterSeq = 0)`,
and `exportMessages`. `AgentRuntime` exposes `createSession`, `session`, `listSessions`,
`restoreSession`, `listSessionInfos`, `deleteSession`, `registerTool`, `registerHostTool`,
`unregisterTool`, `registerProviderBridge`, `providerEmit`, `providerComplete`, `completeTool`,
`toolProgress(invocationId, delta)`, `registerHook`, `unregisterHook`, `hookRespond`, and
`shutdown`. `registerHook(config)` returns the hook ID; `hookRespond(requestId, response)` answers a
`hook.request` event (`response` is `{result: ...}` or `{error: ...}`) and rejects with
`invalid_argument` for a wrong shape while leaving the request pending. `toolProgress` emits a bounded `tool.progress`
delta (a full queue rejects with `tool_progress_queue_full`; yield and resend); `cancelInvocation`
emits one cancellation-form `tool.completed` for that invocation and the turn continues, while a late
`completeTool` rejects with `not_found`. The event iterator pulls batches on demand through `next_batch` (at most 64 events per pull)
with a bounded native-to-JS callback and throws `invalid_state` if a second `next` is requested while
one is in flight. A second `providerEmit` on a full queue raises `provider_queue_full`; yield and resend
the same chunk rather than dropping it.

`restoreSession(restore)` and `listSessionInfos()` extend the same surface: persist the session ID,
profile, and `exportMessages()` result (`{session_id, profile, messages}`); on restart construct a new
`AgentRuntime`, register the same provider bridge or provider config, then call
`await runtime.restoreSession({ session_id, profile, messages })` to continue with the original ID (the
default in-memory store only; duplicate IDs reject with `invalid_state`). `listSessionInfos()` returns
`{session_id, profile}` entries. If the original ID is not needed, `createSession` with
`initial_messages` seeds a fresh session from the same export.

`createControlledSession(config, options)` wraps the session in a `ControlledSession` that pumps
events internally, drives host actions and approvals, auto-subscribes subagent child streams, and
resolves `run(input)` with the terminal outcome. Its full semantics — the shared per-runtime
approval hook, `autoAllow` policy, `ActionContext` (`progress(delta)`, `signal: AbortSignal`),
`cancelInvocation`, and the close/checkout lifecycle — are shared with the Rust wrapper and
documented once in [Controlled sessions](#controlled-sessions-approvals-and-outcome-style-runs).
Quick sketch:

```js
const runtime = new AgentRuntime({});
await runtime.registerAction({
  name: 'write_note',
  title: 'Write note',
  description: 'Persist a note',
  risk: 'write',
  parameters: { type: 'object', properties: { text: { type: 'string' } }, required: ['text'] },
  execute: async (args, ctx) => {
    await ctx.progress('writing note');
    return storeNote(args.text, ctx.signal); // stops early if ctx.signal aborts
  },
});
const session = await runtime.createControlledSession(
  { profile: { provider_id: 'script', model: 'fixture', tools: ['write_note'] } },
  { approval: async (request) => askUserInUi(request), autoAllow: ['read'] },
);
session.onEvent((event) => {
  renderEvent(event); // stream to the UI
  if (event.type === 'tool.invocation_requested' && userHitsStop()) {
    void session.cancelInvocation(event.data.invocation_id); // cancels this action, turn continues
  }
});
const outcome = await session.run({ text: 'save my note' });
await session.close();
```

For a headless Node CLI host (no Electron), see [CLI hosts](#cli-hosts) and the runnable
[examples/node-cli/](../examples/node-cli/). Electron-specific sandbox, preload, and packaging
rules live under [GUI integration kits](#gui-integration-kits).

## C ABI and C++

Build and install the SDK:

```sh
cmake -S . -B build/sdk -G Ninja -DCMAKE_BUILD_TYPE=Release -DAXIOM_BUILD_QT=OFF
cmake --build build/sdk
ctest --test-dir build/sdk -R '^(c_|cpp_)' --no-tests=error --output-on-failure
cmake --install build/sdk --prefix build/install
```

For the Qt adapter also configure with `-DAXIOM_BUILD_QT=ON` and a Qt6 Core development kit.

External projects consume the installed package through these targets:
`AxIom::shared`, `AxIom::static`, `AxIom::cpp`, `AxIom::cpp_static`, and (with
`COMPONENTS Qt`) `AxIom::qt`.

```cmake
find_package(AxIom CONFIG REQUIRED) # add COMPONENTS Qt when linking AxIom::qt
add_executable(host host.cpp)
target_link_libraries(host PRIVATE AxIom::cpp) # or AxIom::cpp_static for static linking
```

C++17 RAII host (illustrative; JSON parsing uses the host's chosen library):

```cpp
#include "axiom/axiom.hpp"
#include <cstdio>

int main() {
    auto created = axiom::Runtime::create("{}");
    if (!created.is_ok()) { std::fprintf(stderr, "%s\n", created.error.c_str()); return 1; }
    axiom::Runtime runtime = std::move(*created);

    if (!runtime.register_provider_bridge(R"({"id":"script"})").is_ok()) return 2;
    if (!runtime.register_tool(R"({"name":"echo","description":"Echo","parameters":{"type":"object","properties":{"text":{"type":"string"}},"required":["text"]}})").is_ok()) return 3;

    auto sid = runtime.create_session(R"({"profile":{"provider_id":"script","model":"fixture","tools":["echo"]}})");
    if (!sid.is_ok()) return 4;
    auto session_result = runtime.session(*sid);
    if (!session_result.is_ok()) return 5;
    axiom::Session session = *session_result;

    auto stream_result = session.subscribe(0);
    if (!stream_result.is_ok()) return 6;
    axiom::EventStream stream = std::move(*stream_result);

    auto turn = session.submit(R"({"text":"echo me"})");
    if (!turn.is_ok()) return 7;

    for (;;) {
        auto batch = stream.poll(250);
        if (batch.code == 1) continue;   // poll timeout: no value, no error
        if (!batch.is_ok()) break;       // closed or shutdown
        // Parse *batch with the host JSON library. Answer provider.request through
        // runtime.provider_emit/provider_complete and tool.invocation_requested through
        // runtime.complete_tool(invocation_id, tool_output_json), then stop after the
        // turn.completed/turn.failed/turn.cancelled event.
        break; // illustrative
    }
    // Destructor order: stream.close() (also done by ~EventStream) -> runtime.shutdown() -> wrappers.
    (void)runtime.shutdown();
    return 0;
}
```

`Result<T>` carries `{int32_t code, std::string error, std::optional<T> value}`; poll timeout is
`code == 1` with no value and no error, and `Result<void>` is the no-value specialization.
`axiom::Runtime` and `axiom::EventStream` are move-only; `axiom::Session` holds shared runtime ownership
and its destructor does not delete the server-side session. Error strings are copied from the TLS
last-error immediately after a failing call.

Tool progress and per-invocation cancellation use `axiom_tool_progress(runtime, invocation_id, delta)`
and `axiom_session_cancel_invocation(runtime, session_id, invocation_id)` (C++ `Runtime::tool_progress`
/ `Runtime::session_cancel_invocation` and `Session::cancel_invocation`). Progress deltas are bounded
(16 KiB) and may return `invalid_state` `tool_progress_queue_full` (yield and resend the same delta);
progress events always precede that invocation's `tool.completed`. Cancelling one invocation emits one
cancellation-form `tool.completed` and lets the turn continue.

Host hooks over the C ABI / C++ (register, receive `hook.request`, respond outside the pump):

```cpp
uint64_t hook_id = 0;
if (!axiom_hook_register(runtime_raw, R"({"kind":"prompt_source"})", &hook_id) == 0) { /* error */ }
// or: auto hook = runtime.hook_register(R"({"kind":"on_tool_call"})"); // C++ wrapper
// On each polled event:
//   if (type == "hook.request") dispatch it (UI thread / worker) and return to polling;
//   answer out of band with a HookResponse:
//     {"result": {"fragments": [Message]}}        for prompt_source
//     {"result": {"arguments": {...} | "output": ToolOutput}} for on_tool_call
auto answered = runtime.hook_respond(
    request_id, R"({"result":{"fragments":[{"role":"system","content":[{"type":"text","text":"ctx"}],"tool_calls":[]}]}})");
// Later: runtime.hook_unregister(hook_id);
```

Or register action metadata with `axiom_action_register` (`runtime.action_register(action_json)`) and
unregister with `axiom_action_unregister` (`runtime.action_unregister(name)`). Never block the event
pump waiting for a hook response; a pending hook is cancelled by turn cancellation or
`axiom_runtime_shutdown`. Responses are validated before consumption, so a malformed shape returns
`invalid_argument` and the request stays pending. Pending requests are bounded by `event_capacity`; a
full table fails the turn with `invalid_state` / `hook_queue_full`.

C ABI ownership and threading rules are fixed by [`crates/axiom-capi/ABI.md`](../crates/axiom-capi/ABI.md):
output strings are allocated by Rust and freed with `axiom_string_free` (list/export) or
`axiom_events_free` (poll batches); `axiom_version` and `axiom_last_error` are borrowed; freeing `NULL`
is safe; runtime handles may cross threads for non-destroy calls while streams are single-consumer; the
host serializes close/free with all calls on the same handle and waits for an in-flight poll to exit
before closing.

Session persistence recipe (C ABI / C++):

1. Run turns, then call `axiom_session_export_messages` (or `session.export_messages()`) and persist
   `{session_id, profile, messages}` in host storage. `axiom_session_list_info` /
   `runtime.session_list_info()` returns `{"session_id": .., "profile": ..}` entries for every live
   session.
2. On restart create the runtime, register the same provider/bridge and tools, then call
   `axiom_session_restore(runtime, restore_json, &session_id)` (`runtime.session_restore(json)` with
   `{"session_id":..,"profile":..,"messages":[..]}`). The session keeps its original ID, `session.created`
   is the first event on its new stream, and its history continues from the restored messages. This path
   uses the runtime's default in-memory store; duplicate IDs return `invalid_state`.
3. If the host does not need the original ID, `axiom_session_create` with `initial_messages` is an
   equivalent way to seed a fresh session from the stored history.

## GUI integration kits

The adapters for GUI frameworks are integration kits built on top of the language
bindings above: Electron wraps the Node/TypeScript binding, Tauri v2 wraps the Rust
binding, and Qt wraps the C++ binding. They add framework plumbing (event-loop
dispatch, IPC, packaging rules); the runtime, event contract, and tool backfill stay
exactly as described in the language sections.

### Electron (Node/TypeScript kit)

Electron rules:

- Load `@axiom-native/agent` only in the main process. Preload exposes only submit/cancel/subscribe
  callbacks, session lookup, and an example-only smoke-result hook through `contextBridge`; renderer
  code never receives the runtime handle or credentials.
- Keep `sandbox: true`, `contextIsolation: true`, and `nodeIntegration: false`. Forward only events for
  sessions owned by the sending window; subscribe child streams by `child_session_id` on
  `subagent.started`.
- Stop event pumps and revoke/cancel pending work when a window is destroyed; close iterators on quit.
- Packaging must keep `.node` outside asar (`asarUnpack`). `npm run smoke` passes `--no-sandbox` to the
  Chromium launch in headless/CI environments; the renderer sandbox preference stays enabled.

See [examples/electron/](../examples/electron/) and its [README](../examples/electron/README.md).

### Qt6 (C++ kit)

For the Rust/Node-style outcome and approval conveniences, Qt hosts use `approvalRequested` /
`resolveApproval` (below) and detect terminal events on the `event` signal; there is no
C++ controlled-session wrapper — see
[Controlled sessions](#controlled-sessions-approvals-and-outcome-style-runs).

- Link `AxIom::qt` with `find_package(AxIom CONFIG REQUIRED COMPONENTS Qt)`. Construct
`AxiomClient(std::unique_ptr<axiom::Runtime>)`, register bridges/tools in the backend with
`registerProviderBridge` / `registerHostTool`, create sessions with `createSession`, and register tool
handlers with `registerHandler`. `subscribe(session, afterSeq)` starts at most one consumer worker
`QThread` per session, polling with 250 ms timeouts and delivering `event(const QJsonObject&)` and
manual `toolRequested(quint64 invocation, const QString& name, const QJsonObject& args)` through
`Qt::QueuedConnection`. Each stream has at most one unconsumed forwarded batch before the next batch is
read. Handlers run on a dedicated `QThreadPool` and complete through the thread-safe C ABI; when a
handler is registered, no manual `toolRequested` signal is emitted, preventing double backfill.

Hook bridge: `registerHook(config_json)` / `unregisterHook(hook_id)` wrap `axiom_hook_register` /
`axiom_hook_unregister`; `hookRequested(quint64 request_id, const QString& kind, const
QJsonObject& payload)` is emitted for every `hook.request` on the GUI thread, and the host answers
with `respondHook(request_id, response)` (a `HookResponse` JSON object) without blocking the event
pump. `registerAction` is a thin wrapper over `axiom_action_register` plus the handler map, and the
AxiomClient constructor registers the runtime-owned `on_tool_call` approval hook. Approval requests
are answered by the runtime hook bridge: `approvalRequested` plus `resolveApproval(invocation, allow)`
remain as aliases over the same path, and `setInteractiveApproval(false)` denies non-read actions
with `permission_denied` / `approval required`. Pending approvals are denied on cancel, unsubscribe,
shutdown, and destruction.

Session access: `restoreSession(restore_json)` wraps `axiom_session_restore` for a
`{"session_id":..,"profile":..,"messages":[..]}` payload and returns the preserved session ID; it does
not start a stream worker, so call `subscribe(session_id)` explicitly after restoring.
`listSessionsInfo()` wraps `axiom_session_list_info` and returns its `{session_id, profile}` JSON array
unchanged for the host to parse. `toolProgress(invocation_id, delta)` wraps `axiom_tool_progress` and
returns `false` for unknown or completed invocations (`not_found`) or a full progress queue
(`tool_progress_queue_full`; yield and resend the same delta). `cancelInvocation(session_id,
invocation_id)` wraps `axiom_session_cancel_invocation`, cancelling only that active invocation while
its turn continues; the invocation yields one cancelled `tool.completed` (`is_error: true`,
`error.code: "cancelled"`) and any pending local approval for it is denied.

Call `shutdown()` to request interruption of stream workers and wait for the handler pool; `closed()` is
emitted after workers and pool tasks finish and the runtime is released. Wait for `closed()` (or join
destruction) before destroying the client. The full host pattern is in
[examples/qt/main.cpp](../examples/qt/main.cpp).

### Tauri v2 (Rust kit)

`crates/axiom-tauri` compiles without the optional `tauri` feature and introduces no WebView dependency.
Enable `features = ["tauri"]` to build `AgentState` and the commands `axiom_create`, `axiom_restore`,
`axiom_list_sessions`, `axiom_submit`, `axiom_run`, `axiom_subscribe`, `axiom_unsubscribe`,
`axiom_cancel`, `axiom_set_context`, `axiom_complete_tool`, `axiom_hook_register`,
`axiom_hook_unregister`, `axiom_hook_respond`, `axiom_ensure_approval_hook`,
`axiom_register_action`, `axiom_unregister_action`, `axiom_set_auto_allow`,
`axiom_set_approval_channel`, `axiom_tool_progress`, `axiom_cancel_invocation`,
`axiom_export_messages`, and `axiom_delete`. `axiom_hook_register`/`axiom_hook_unregister`/
`axiom_hook_respond` are window-scoped: hooks and pending hook requests are owned by the window
that registered/received them, and another window receives `not_found`; `hook.request` events arrive
through the existing subscription channel and must be answered from the frontend without blocking
the channel handler. `axiom_run` and the approval commands provide the outcome-style and approval
conveniences of [Controlled sessions](#controlled-sessions-approvals-and-outcome-style-runs) to
frontends; `axiom_restore` accepts `{session_id, profile, messages}`, preserves the ID on the
default in-memory store, and assigns the restored session to the calling window;
`axiom_list_sessions` returns only the calling window's `{session_id, profile}` entries.

Backend setup (illustrative, matching [examples/tauri](../examples/tauri/)):

```rust
use axiom_runtime::Runtime;
use axiom_tauri::AgentState;
use tauri::Manager;

fn run() {
    // Register providers, bridges, and tools in backend code only; never accept credentials
    // or arbitrary provider configuration from the frontend.
    let runtime = Runtime::new(axiom_core::RuntimeConfig::default()).expect("create runtime");
    let state = AgentState::new(runtime);
    // Optional: observe forwarded batches (e.g. dispatch bridge requests) in the single consumer
    // task instead of opening a second subscription:
    // state.set_event_observer(Some(Arc::new(|batch| { /* dispatch provider.request */ })));

    tauri::Builder::default()
        .manage(state)
        .invoke_handler(tauri::generate_handler![
            axiom_tauri::axiom_create,
            axiom_tauri::axiom_submit,
            axiom_tauri::axiom_subscribe,
            axiom_tauri::axiom_unsubscribe,
            axiom_tauri::axiom_cancel,
            axiom_tauri::axiom_complete_tool,
            axiom_tauri::axiom_hook_register,
            axiom_tauri::axiom_hook_unregister,
            axiom_tauri::axiom_hook_respond,
            axiom_tauri::axiom_export_messages,
            axiom_tauri::axiom_delete,
        ])
        .on_window_event(|window, event| {
            if let tauri::WindowEvent::Destroyed = event {
                let state = window.state::<AgentState>().inner().clone();
                let label = window.label().to_owned();
                tauri::async_runtime::spawn(async move {
                    state.cleanup_window(&label).await;
                });
            }
        })
        .run(tauri::generate_context!())
        .expect("run Tauri application");
}
```

Frontend (`@tauri-apps/api/core`):

```js
import { invoke, Channel } from '@tauri-apps/api/core';

const sessionId = await invoke('axiom_create', { config });
const channel = new Channel();
channel.onmessage = async (events) => { // install callback before subscribing
  for (const event of events) {
    if (event.type === 'tool.invocation_requested') {
      await invoke('axiom_complete_tool', {
        invocationId: event.data.invocation_id,
        output: { is_error: false, result: 'ok' },
      });
    }
    if (event.type === 'hook.request') {
      // Answer out of band; never block the channel handler on user input.
      await invoke('axiom_hook_respond', {
        requestId: event.data.request_id,
        response: { result: { fragments: [] } },
      });
    }
    if (event.type === 'subagent.started') {
      const childId = event.data.child_session_id;
      const childChannel = new Channel();
      childChannel.onmessage = (childEvents) => { /* handle child events */ };
      await invoke('axiom_subscribe', { sessionId: childId, afterSeq: 0, onEvent: childChannel });
    }
  }
};
await invoke('axiom_subscribe', { sessionId, afterSeq: 0, onEvent: channel });
// Outcome-style alternative to submit + watching turn.completed yourself:
const outcome = await invoke('axiom_run', { sessionId, input: { text: 'hello' } });
// outcome: {status: 'completed', reason, final_message, usage} | {status:'failed', error} | {status:'cancelled'}
```

Command parameters are camelCase from JS (`sessionId`, `afterSeq`, `onEvent`, `invocationId`), while
JSON payload fields stay snake_case per schema v2 (`initial_messages` and `TurnInput` accept image
parts unchanged). `AgentState` binds each created session to the
calling window; submit, cancel, complete-tool, export, delete, subscribe, and unsubscribe reject
foreign-window sessions. Child sessions are bound to the parent window when `subagent.started` is
observed; the host subscribes each child channel from its own `after_seq = 0`, and the parent stream
never mirrors child events. On window destruction call `cleanup_window` (stops subscription tasks and
cancels active turns owned by the window); on application exit call `AgentState::shutdown` after
stopping subscriptions. See [examples/tauri/](../examples/tauri/).

## Multimodal input (schema v2)

User turns and user messages accept inline base64 image parts alongside text:

```json
{"type":"image","source":{"kind":"base64","media_type":"image/png","data":"iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg=="},"detail":"auto"}
```

Submit images through `TurnInput.images` (appended after the text part; `text` may be blank only when
`images` is non-empty) or put image parts in a `user` message of `initial_messages` / restored history:

```json
{"text":"describe this","images":[{"type":"image","source":{"kind":"base64","media_type":"image/png","data":"…"}}]}
```

- `source.kind` is `"base64"` only in v2; URL or other kinds return `invalid_argument` (the runtime never
  fetches URLs or files). `media_type` is one of `image/png`, `image/jpeg`, `image/webp`, `image/gif`;
  `data` is standard RFC 4648 padded base64 with no whitespace or data URI prefix. Unknown fields are
  rejected.
- `detail` is optional `"low" | "high" | "auto"`: OpenAI forwards it; Anthropic has no equivalent and
  ignores it (the request shape is otherwise unchanged).
- Image parts are valid only in `user` messages and `TurnInput.images`; `system`, `assistant`, and `tool`
  messages reject images, and tool results stay serialized `ToolOutput` text JSON. Model image output is
  not part of v2.
- Limits (compile-time constants, decoded bytes): `MAX_IMAGE_BYTES` = 5 MiB per image,
  `MAX_IMAGES_PER_MESSAGE` = 8 per message/turn, `MAX_MESSAGE_IMAGE_BYTES` = 20 MiB per message,
  `MAX_TURN_IMAGE_BYTES` = 20 MiB per turn, `MAX_HISTORY_IMAGE_BYTES` = 64 MiB across
  `initial_messages`/restored history. Violations return `invalid_argument` before a turn starts.
- Provider behavior: a built-in provider that cannot accept images (or whose model/gateway rejects them)
  fails the turn with `provider_error`; the runtime never strips an image part and retries as text.
  Bridge providers receive the image parts inside `provider.request`'s `ChatRequest.messages` and must
  map or reject them (a completion error becomes `provider_error`).
- History/export: inline base64 is stored and returned verbatim by `export_messages`; events never
  carry image parts (`provider.request` is the only bridge event containing the request), and image
  bytes are redacted from `Debug`, errors, logs, and diagnostics. Hosts handle storage size/privacy for
  exported history themselves.

Binding types: Node exports `ImagePart`, `ImageSource`, and `ImageDetail` and types `Message.content`
as `Array<TextPart | ImagePart>` and `TurnInput.images?: ImagePart[]`; Tauri and Qt/C++ pass JSON
through unchanged (C ABI `abi_version` stays 1 while event `schema_version` becomes 2).

Native Rust tools implement `axiom_core::Tool` and register with `Runtime::register_tool`; prompt
sources, turn hooks, and dynamic tool providers use `register_prompt_source`, `register_turn_hook`, and
`register_tool_provider`. See [tools-and-extensions.md](tools-and-extensions.md).

## Destruction and lifecycle checklist

1. Stop submitting new turns and cancel active turns you want to drain to terminal events.
2. Close or unsubscribe every event stream (releases the single consumer cursor). For Node, call
   `iterator.return()` or `runtime.shutdown()`. For Qt, wait for `closed()` after `shutdown()`. For
   Tauri, await `cleanup_window` / `AgentState::shutdown`.
3. Call `runtime.shutdown()` (idempotent; stops accepting work, cancels sessions, wakes poll/backpressure
   waiters, and reaps the manager thread).
4. Release runtime/session/stream wrappers. In the C ABI, never race close/free against an in-flight
   poll on the same handle; wait for the poll call to return before closing the stream and freeing the
   runtime. Free output strings with the matching free function exactly once.

## Related documentation

- [Architecture](architecture.md)
- [Sessions and events](sessions-and-events.md)
- [Providers](providers.md)
- [Tools and extensions](tools-and-extensions.md)
- [Observability](observability.md)
- [Documentation index](README.md)
