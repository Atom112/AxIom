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
- Progress: host tools call `Runtime::tool_progress(invocation_id, delta)` and Rust tools call
  `ToolContext::progress.emit(delta)` (or `ToolProgress::silent()` when no channel is attached). The
  delta must be non-empty and at most `MAX_TOOL_PROGRESS_DELTA_BYTES` (16 KiB), else `invalid_argument`;
  a full progress queue returns `invalid_state` with message `tool_progress_queue_full` and the caller
  must yield and resend the same delta. Progress is accepted only while the invocation is active
  (`not_found` afterward; for a host invocation, `not_found` as soon as `complete_tool` has accepted
  the result). Every `tool.progress` for an invocation is published before that invocation's
  `tool.completed`: the turn driver removes the active entry and flushes the progress queue before
  completing it, and turn cancellation/failure cleanup flushes before emitting cancellation or
  failure events. Binding surfaces: C ABI `axiom_tool_progress`, C++ `Runtime::tool_progress`, Node
  `AgentRuntime.toolProgress`, Tauri `axiom_tool_progress`.
- Per-invocation cancellation: `Session::cancel_invocation(invocation_id)` (or
  `Runtime::cancel_invocation(session_id, invocation_id)`) cancels one active invocation — Rust or
  host, including a subagent wait — without cancelling the turn. It emits exactly one
  cancellation-form `tool.completed` for that invocation and the turn continues to the next iteration;
  unknown, completed, or other-session invocations return `not_found`, and a host invocation whose
  result was already submitted returns `invalid_state`. Existing turn-level cancellation still revokes
  every unfinished invocation and ends with `turn.cancelled`. Binding surfaces: C ABI
  `axiom_session_cancel_invocation`, C++ `Session::cancel_invocation` /
  `Runtime::session_cancel_invocation`, Node `Session.cancelInvocation`, Tauri
  `axiom_cancel_invocation`.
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
  retries reuse the same request without rerunning hooks. Built-in context-budget trimming runs
  before hooks, so hooks receive the already-trimmed request and must keep it within
  `AgentProfile.context_budget`; a request over budget after hooks fails the turn with
  `invalid_argument` (`context_budget_exceeded`) without sending it.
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

## Actions and approvals

An action is a tool plus human-facing metadata: a display `title` and an `ActionRisk`
(`Read`, `Write`, or `Destructive`). `ApprovalHook` (in
[`crates/axiom-runtime/src/host.rs`](../crates/axiom-runtime/src/host.rs)) is a `TurnHook` that gates
registered tool names through a host-supplied `ApprovalHandler`. For the ready-made wrapper that
combines approvals with outcome-style runs and child-stream auto-pumps (Rust
`ControlledSession`, Node `createControlledSession`, Tauri `axiom_run` + approval commands), see
the "Controlled sessions" section of [embedding.md](embedding.md#controlled-sessions-approvals-and-outcome-style-runs).

- Register once per runtime with `Runtime::register_approval_hook(handler, policy)`, which registers
  the hook and returns the shared `ApprovalHook` for action registration. The hook is snapshotted at
  the start of the next turn like any turn hook. `ApprovalPolicy::auto_allow` lists risks that run
  without consulting the handler; the default policy auto-allows `[Read]`.
- Register actions with `hook.register_action(name, title, risk)` (metadata only; rejects duplicate
  names, and a blank title falls back to the name), or the one-call helpers
  `Runtime::register_host_action(hook, tool, title, risk)` and
  `Runtime::register_tool_action(hook, tool, title, risk)`, which register the host/Rust tool and its
  metadata together and roll back the tool registration when the metadata is rejected.
- `on_tool_call` consults the policy: auto-allowed risks and unregistered tools (including
  `axiom_spawn_subagent` and plain host/Rust tools) pass through; gated risks await
  `handler.approve(ApprovalRequest)`, which receives the session, turn, invocation, and tool-call
  IDs, tool name, title, risk, and arguments. The await is cancellable with the turn.
- `ApprovalDecision::Deny` short-circuits execution into a failed `ToolOutput`
  (`permission_denied`, message `denied by user`) emitted as `tool.completed` without running the
  tool. The denial is written to tool history like any failed result, so the model sees it and can
  adjust. `ApprovalDecision::Output(output)` supplies any custom short-circuit `ToolOutput` (for
  example a denial with a host-specific message), and `ApprovalDecision::AllowWithArguments(args)`
  rewrites the call arguments before the usual schema revalidation. An `Err` from the handler
  terminates the turn like any extension error.

```rust
use std::sync::Arc;

use axiom_runtime::host::{ActionRisk, ApprovalDecision, ApprovalPolicy, ApprovalRequest};

struct Prompt; // host UI: returns Allow after asking the user
#[async_trait::async_trait]
impl axiom_runtime::host::ApprovalHandler for Prompt {
    async fn approve(&self, _req: ApprovalRequest) -> axiom_core::Result<ApprovalDecision> {
        Ok(ApprovalDecision::Allow)
    }
}

let hook = runtime.register_approval_hook(
    Arc::new(Prompt),
    ApprovalPolicy { auto_allow: vec![ActionRisk::Read] },
)?;
runtime.register_host_action(&hook, note_spec, "Edit note", ActionRisk::Write)?;
```

## Host hooks over the C ABI

Phase 1 exposes two hook kinds over the language-neutral bridge: `prompt_source` and
`on_tool_call` (including approval policy and action registration). Rust embeddings keep using the
traits above directly; every ABI-based host uses the same runtime path:

- `axiom_hook_register(runtime, hook_config_json, &hook_id)` registers a `HookConfig`
  (`kind: "prompt_source" | "on_tool_call"`; `before_iteration`, `after_iteration`, and
  `tool_provider` are reserved and rejected with `invalid_argument` until a later phase). An
  `on_tool_call` registration may carry `approval_policy: {"auto_allow": [...]}` (default
  `["read"]`); it installs the internal `ApprovalHook` backed by the same event bridge.
- `axiom_action_register(runtime, action_json)` registers a host tool plus its approval metadata
  (`ActionConfig = {tool, title, risk}`) atomically; `axiom_action_unregister(runtime, name)` removes
  both. A blank title falls back to the tool name.
- Hook calls arrive on the session event stream as `hook.request` events
  (`{hook_id, request_id, kind, payload}`): `prompt_source` carries `{}`; `on_tool_call` carries
  `{invocation_id, tool_call_id, call}` plus `approval: {title, risk}` for approval-gated calls.
  The host answers out of band with `axiom_hook_respond(runtime, request_id, response_json)` where
  the response is exactly one of `{"result": ...}` or `{"error": {code, message}}`.
- Responses are validated before consumption: a malformed shape returns `invalid_argument` and the
  request stays pending for a corrected reply. `prompt_source` returns `{"fragments": [Message]}`;
  `on_tool_call` returns `{"arguments"?: object, "output"?: ToolOutput}` (`arguments` is revalidated
  against the tool schema; `output` short-circuits execution). For approval-gated calls,
  `{"result": {}}` allows, `{"result": {"output": ToolOutput}}` supplies the denial/short-circuit
  output, and `{"error": ...}` fails the turn.
- Pending hook requests are bounded by `event_capacity`; a full table fails the turn with
  `invalid_state` / `hook_queue_full`. Each `request_id` is one-shot (duplicate/late/unknown replies
  return `not_found`). Cancellation and shutdown unblock the wait and remove pending entries. The
  host's event pump must never block waiting for a hook response: dispatch the work and answer from
  the UI thread or a worker.

Host bindings are thin wrappers over these exports: Node exposes `AgentRuntime.registerHook`,
`unregisterHook`, `hookRespond`; all `ControlledSession`s on one `AgentRuntime` share a single
runtime-owned approval hook (registered on the first session, unregistered when the last closes),
and the session answering a `hook.request` applies its own `autoAllow` policy before consulting its
approval handler. Qt exposes `AxiomClient.registerHook`, `unregisterHook`, `respondHook`, and the
`hookRequested` signal, with `registerAction`/`setInteractiveApproval`/`resolveApproval`/
`approvalRequested` kept as aliases over the same path. See [embedding.md](embedding.md). When
interactive approval is off, Qt write/destructive actions are denied with `permission_denied` and
message `approval required`; Node's `ControlledSession` preserves `denied by user` for denied
decisions and `approval required` when no approval handler is configured. Node's `ControlledSession`
also exposes per-action progress and cancellation through `ActionContext` (`progress(delta)` and
`signal`) and `ControlledSession.cancelInvocation(invocationId)`; these are binding wrappers over the
runtime semantics described above.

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
