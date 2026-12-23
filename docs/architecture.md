# Architecture

## Runtime boundary

AxIom is an in-process agent runtime. The host application owns credentials, UI, tool
implementations, storage policy, and application lifecycle; AxIom owns the model loop, event streams,
cancellation, subagents, and persistence hooks. The runtime makes no cloud calls of its own beyond the
configured model providers and ships no UI, database, sandbox, or local inference.

## Components

| Component | Crate / path | Responsibility |
|---|---|---|
| Core | `crates/axiom-core` | Wire types, configuration and validation, events, errors, traits, telemetry constants, schema source |
| Providers | `crates/axiom-providers` | OpenAI-compatible and Anthropic streaming HTTP clients, SSE decoding, retry policy |
| Runtime | `crates/axiom-runtime` | Sessions, turns, iterations, event bus, tool registry, extensions, subagents, stores, bridge, telemetry |
| C ABI | `crates/axiom-capi` | Stable opaque handles, JSON boundary, error mapping, logging callback |
| Rust direct | `axiom_runtime::Runtime` | Native in-process embedding |
| C ABI | `include/axiom/axiom.h` | C and other language bindings through JSON strings and handles |
| C++17 | `include/axiom/axiom.hpp` | RAII wrappers over the C ABI (`axiom::Runtime`, `Session`, `EventStream`) |
| Qt6 | `bindings/axiom-qt` | `AxiomClient` event-loop adapter with queued signals and handler thread pool |
| Node / Electron | `bindings/axiom-napi` | napi-rs binding directly over the runtime, async event iterator, JS tool handlers |
| Tauri v2 | `crates/axiom-tauri` | Window-owned sessions, `Channel` forwarding, optional `tauri` feature |

Host adapters convert types, lifetimes, and threading only; the turn loop, defaults, and error mapping
remain in Rust. Usage lives in [embedding.md](embedding.md).

## Runtime lifecycle

`Runtime::new(config)` creates a cloneable shell over shared `Arc` state backed by the in-memory
`MemorySessionStore`. `Runtime::with_store(config, store)` injects a custom `SessionStore`. Both
validate `RuntimeConfig` and provider configurations before creating runtime state.

A dedicated manager thread owns a Tokio multi-threaded runtime and worker pool. `worker_threads`
defaults to `min(4, available_parallelism)`, falling back to 1 on probe failure; an explicit positive
value overrides it. External callers hold only a handle and never run the loop on the host executor.

Critical sections are short: they allocate IDs, look up tables, reserve active slots, and take
snapshots. Locks are never held across `.await` points or host callbacks. A blocking `Runtime` must not
be dropped inside an asynchronous context.

`shutdown()` is idempotent: it stops accepting new work, cancels active and queued turns, closes
session buses to wake stream and backpressure waiters, and reaps the manager thread. Explicit teardown
does not require delivering terminal events when no consumer exists; hosts normally cancel and drain to
terminal state first. Dropping the last `Runtime` clone triggers shutdown without waiting.

## Session, turn, and iteration model

A session captures an `AgentProfile` (provider, model, system prompt, generation params, tool filter,
`max_iterations`, `tool_concurrency`, and `turn_policy`) at creation. `turn_policy = "reject"` rejects a
second submission with `session_busy`; `"fifo"` queues it.

Each session runs one turn at a time through a single serial driver:

```mermaid
sequenceDiagram
    participant Host
    participant Runtime
    participant Provider
    participant Tool
    Host->>Runtime: submit TurnInput
    Runtime-->>Host: turn.started
    loop max 1..=max_iterations
        Runtime-->>Host: iteration.started
        Runtime->>Provider: stream_chat
        Provider-->>Runtime: deltas / usage / finish
        Runtime-->>Host: text.delta / reasoning.delta*
        Runtime-->>Host: message.completed
        opt assistant message has tool calls
            Runtime-->>Host: tool.invocation_requested*
            Host->>Runtime: complete_tool (or Rust Tool)
            Runtime-->>Host: tool.completed*
        end
    end
    Runtime-->>Host: turn.completed / turn.failed / turn.cancelled
```

The user input is staged once per turn; temporary prompt fragments are not persisted. Each request is
built from the system prompt, extension prompt fragments, committed history, and staged messages.
Retries do not add iterations. `message.completed` marks assembly of the assistant message; tool calls
are executed before the next iteration. On the last allowed iteration with tool calls, the turn ends
with `reason = max_iterations` without another model request.

Tool results are serialized `ToolOutput` values placed into history at the original call index with
matching `tool_call_id`. Per-iteration usage takes the last cumulative snapshot; turn usage is summed
across iterations. On success the staged turn is committed atomically through `SessionStore::append`
before `turn.completed` is emitted. On failure or cancellation the staged turn is discarded.

## Events, backpressure, and cancellation

Each session bus assigns contiguous per-session `seq` values starting at 1 on write. Ordering is defined
by `seq`; `ts_ms` is informational. Each session has a single event consumer; batches return available
events up to 64 without waiting to fill. When the bounded queue is full, production pauses instead of
dropping events. Replay cursors, resubscription bounds, timeouts, and error codes are specified in
[sessions-and-events.md](sessions-and-events.md).

Cancellation is cooperative through a per-turn token that interrupts provider requests, retry sleeps,
tools, bridge streams, and subagent waits. Cleanup emits cancellation-form `tool.completed` events for
unfinished invocations, paired `subagent.finished` events where applicable, and exactly one terminal
`turn.cancelled`.

## Subagents, extensions, and provider bridges

The built-in `axiom_spawn_subagent` tool creates an isolated child session (stream starting at its own
`seq = 1`) under the root depth 0 and maximum nesting depth 3, with at most 4 active subtasks per
runtime. Child events are not mirrored into the parent stream; the parent receives `subagent.started`
and `subagent.finished` plus its own `tool.completed`.

Extensions — prompt sources, turn hooks, and tool providers — are snapshotted at the start of the next
turn in registration order. Provider bridges expose host-driven streaming through `provider.request`,
`provider_emit`, and `provider_complete`. Details and error paths are in
[tools-and-extensions.md](tools-and-extensions.md) and [providers.md](providers.md).

## Persistence

The default `MemorySessionStore` keeps committed history isolated by session ID. A custom
`SessionStore` receives the same staged turn through `append` and supports `load`/`delete`. Hosts save
IDs and profiles, restore sessions with `restore_session`, and use `delete_session_async` for custom
stores; synchronous `delete_session` applies only to the memory store. Import, restore, and delete rules
are detailed in [sessions-and-events.md](sessions-and-events.md).

## Related documentation

- [Sessions and events](sessions-and-events.md)
- [Providers](providers.md)
- [Tools and extensions](tools-and-extensions.md)
- [Embedding guide](embedding.md)
- [Observability](observability.md)
- [Documentation index](README.md)

## Implementation references

- [`crates/axiom-runtime/src/runtime.rs`](../crates/axiom-runtime/src/runtime.rs)
- [`crates/axiom-runtime/src/session.rs`](../crates/axiom-runtime/src/session.rs)
- [`crates/axiom-runtime/src/turn.rs`](../crates/axiom-runtime/src/turn.rs)
- [`crates/axiom-runtime/src/event_bus.rs`](../crates/axiom-runtime/src/event_bus.rs)
- [`crates/axiom-runtime/src/subagent.rs`](../crates/axiom-runtime/src/subagent.rs)
- [`crates/axiom-runtime/src/store.rs`](../crates/axiom-runtime/src/store.rs)
- [`AGENTS.md`](../AGENTS.md) Section 2 for frozen contracts
