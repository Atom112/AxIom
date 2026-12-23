# Tools, extensions, and subagents

## Tool registration and validation

`ToolSpec = { name, description, parameters }`. A tool name must be non-empty, and `parameters` must be
a valid JSON Schema object that declares `"type": "object"`. Tool parameter schemas must be
self-contained: `$ref` URLs pointing at remote resources (e.g. `https://…`) are not fetched or
resolved, and a schema containing one fails registration with `invalid_argument`. Registration
compiles the argument schema; invalid schemas or duplicate tool names return `invalid_argument`.
`unregister_tool` removes a tool by name; an absent name returns `not_found` and an empty name
returns `invalid_argument`.

The runtime registers the built-in `axiom_spawn_subagent` Rust tool automatically. Like any registry
entry it can be removed with `unregister_tool` and replaced by another registration of the same name.

Each turn snapshots static tools and dynamic `ToolProvider` tools, rejects duplicate names across the
merged set, and then applies the session profile's tool filter: omitted `tools` means all available
tools, `[]` disables tools, and a listed set restricts tools to those names. Authorization is checked
again at call time.

Model-requested calls that are unauthorized, unknown to the profile, or fail argument-schema validation
are converted into failed `ToolOutput` values (`invalid_argument`) emitted as `tool.completed`; the
function is never executed. A Rust `Tool` returning an error becomes a failed `ToolOutput` with the
same code and message; a Rust tool returning an invalid `ToolOutput` becomes `internal`. Tool history
stores the serialized `ToolOutput` text as a `tool` message with the original `tool_call_id` at the
original call index, so the model can correct the call.

## Execution and host backfill

Invocation IDs are allocated in call order from a runtime-global counter. Prepared calls execute within
the profile's `tool_concurrency` window; completion order does not change history order.

- Rust tools (`register_tool`): `Tool::call` is awaited directly inside the turn driver.
- Host tools (`register_host_tool`): the runtime registers a one-shot result channel, then emits
  `tool.invocation_requested { invocation_id, tool_call_id, tool_name, arguments }`. The host must fill
  the invocation through `complete_tool(invocation_id, ToolOutput)` (even when no handler exists, the
  host is expected to complete with `not_found`). Binding-specific surfaces are described in
  [embedding.md](embedding.md): Node `registerTool`/`registerHostTool`/`completeTool`, Qt
  `registerHandler`/`toolRequested`/`completeTool`, and Tauri `axiom_complete_tool`.
- `complete_tool` validates `ToolOutput`, removes the pending invocation, and delivers it to the turn.
  `tool.completed` is emitted as soon as a result arrives; the result is placed into the staged tool
  message at the original call index.
- Late, duplicate, or wrong-ID backfills find no active pending invocation and return `not_found`
  without emitting events or mutating history.
- Cancellation produces a cancellation-form `tool.completed` (`is_error: true`,
  `error.code: "cancelled"`) for unfinished invocations in invocation-id order.

## Extension points

Extension traits live in core: `PromptSource`, `ToolProvider`, and `TurnHook`. Register them with
`register_prompt_source`, `register_tool_provider`, and `register_turn_hook`. Each list is snapshotted
at the start of the next turn and run in registration order; all extension calls await and accept
cancellation.

- **PromptSource::contribute**: called once per turn and must return only plain `system` or `user` text
  fragments (no tool calls, `tool_call_id`, or `anthropic_blocks`). System fragments are placed after
  the profile system prompt; user fragments are placed before the turn input. Fragments are temporary
  and never written to committed history.
- **ToolProvider::tools**: called once per turn, before the profile tool filter is applied. Dynamic
  tools are schema-compiled and checked for duplicate names; duplicates or invalid specs fail the turn
  with `invalid_argument`.
- **TurnHook::before_iteration**: runs in registration order after the request is built. It may modify
  the request, including parameters and filtering tools. After hooks run, generation parameters and
  model are revalidated and every tool must be an exact, unchanged spec from the session's allowed set;
  hooks may only filter tools, not modify or add them. `before_iteration` is rerun for each iteration;
  retries reuse the same request without rerunning hooks.
- **TurnHook::on_tool_call**: runs in registration order with the call context and a mutable
  `ToolCall`. Arguments may be changed and are revalidated before execution; the original `id` and
  `name` must remain unchanged (otherwise the turn fails with `invalid_argument`). The first hook
  returning `Some(ToolOutput)` short-circuits later hooks and tool execution, validates the output
  (invalid output fails the turn with `internal`), and emits `tool.completed` without requesting the
  host. Without a short-circuit the tool runs once, after argument validation.
- **TurnHook::after_iteration**: runs in registration order after the tool phase (or immediately after a
  no-tool assistant message) with the current assistant message and ordered tool results (only the
  assistant message when there were no tool calls).

An extension's own `Err` terminates the turn: staged history is discarded and the turn fails (or is
cancelled when the error code is `cancelled`). Ordinary failed `ToolOutput` values continue the loop.

## Subagents

`axiom_spawn_subagent` is the built-in Rust tool. Its arguments are `SpawnArgs`:

- `task`: required non-empty string.
- `profile_overrides`: optional, `deny_unknown_fields`; only `system_prompt`, `model`, and `tools` are
  accepted. Provider, credentials, limits, and generation params cannot be overridden.

Limits and behavior:

- Root depth is 0; `max_subagent_depth` defaults to 3 (`0` disables spawning). Depth is checked first:
  requesting depth greater than the limit returns a failed `ToolOutput` with `invalid_state` and message
  `subagent_depth_limit`.
- At most `max_concurrent_subagents` (default 4) active subtasks per runtime. The runtime uses a
  non-blocking permit acquisition; when saturated it immediately returns a failed `ToolOutput` with
  `invalid_state` and message `subagent_concurrency_limit`, without queuing or creating a child session.
- `profile_overrides.tools` may only shrink the parent's available tool set; requesting a tool outside a
  parent's explicit filter returns a failed `ToolOutput` (`invalid_argument`). A parent with no tool
  filter allows all tools, so any validated override list is narrowing.
- The child is an independent session created through the same session creation logic: it inherits the
  provider, tool registry, and effective profile without copying parent history, emits its own
  `session.created`, and starts its event stream independently at `seq = 1`.
- The parent emits `subagent.started` before submitting the child task, then waits via an internal
  outcome channel without touching the child's event cursor. The host subscribes to the child stream by
  `child_session_id`; the parent stream never mirrors child events and remains pullable while waiting.
- On a completed child turn, the final assistant text is returned as a JSON string `ToolOutput`
  result. Reaching `max_iterations` without a final answer yields a failed result
  (`invalid_state`, `subagent_max_iterations`); failure yields a failed result with the child's error;
  cancellation yields the cancellation form. The parent emits `subagent.finished` and then its own
  `tool.completed`; parent usage does not double-count child usage.
- Cancellation cascades from parent to child; cancelling a child turn does not cancel the parent.
  Permits are always released and `subagent.started`/`subagent.finished` are paired.
- Completed child sessions remain available to the host for export and explicit deletion.

## Reference sources

- [`crates/axiom-core/src/config.rs`](../crates/axiom-core/src/config.rs)
- [`crates/axiom-core/src/model.rs`](../crates/axiom-core/src/model.rs)
- [`crates/axiom-core/src/traits.rs`](../crates/axiom-core/src/traits.rs)
- [`crates/axiom-runtime/src/tool.rs`](../crates/axiom-runtime/src/tool.rs)
- [`crates/axiom-runtime/src/invocation.rs`](../crates/axiom-runtime/src/invocation.rs)
- [`crates/axiom-runtime/src/extensions.rs`](../crates/axiom-runtime/src/extensions.rs)
- [`crates/axiom-runtime/src/subagent.rs`](../crates/axiom-runtime/src/subagent.rs)
- [`crates/axiom-runtime/src/turn.rs`](../crates/axiom-runtime/src/turn.rs)
- [`crates/axiom-runtime/src/runtime.rs`](../crates/axiom-runtime/src/runtime.rs)
- [`crates/axiom-runtime/tests/tools.rs`](../crates/axiom-runtime/tests/tools.rs)
- [`crates/axiom-runtime/tests/extensions.rs`](../crates/axiom-runtime/tests/extensions.rs)
- [`crates/axiom-runtime/tests/subagent.rs`](../crates/axiom-runtime/tests/subagent.rs)
