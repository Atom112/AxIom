# Design: language-neutral host hooks and extensions

> Status: proposal (spike output). Phase 1 is implemented: `prompt_source` and
> `on_tool_call` (including `approval_policy`, action registration, contract
> vectors, and the C/C++/Node/Qt/Tauri surfaces). Phase 2
> (`before_iteration`, `after_iteration`, `tool_provider`) remains and is
> additive. Delete this file when phase 2 lands (AGENTS.md §6).

## Problem and positioning

AxIom's positioning is "有限接口 + 可嵌入的 agent 运行时": a desktop host supplies
polish (UI, permissions, local state) and the runtime owns the agent loop, retries,
cancellation, history, and event ordering. That promise already holds for Rust
embeds, because `PromptSource`, `TurnHook`, `ToolProvider`, `SessionStore`,
`ApprovalHandler`, and `AppContext` are trait objects in `axiom-core` and
`axiom-runtime` (`crates/axiom-core/src/traits.rs:69-99`,
`crates/axiom-runtime/src/extensions.rs:9-48`,
`crates/axiom-runtime/src/host.rs:46-248`). It does not hold across the C ABI:
the exported set in `include/axiom/axiom.h:105-262` has runtime/session lifecycle,
streams, tools, and a provider bridge, but no hook, prompt-source, tool-provider,
approval, or store entry. Every non-Rust host must therefore either live without
per-turn system context, tool-call approval, dynamic tool sets, and runtime-owned
persistence, or re-derive the runtime's semantics by hand. Today that duplication
is literal: Node's `ControlledSession` (`bindings/axiom-napi/ts/control.ts:61-315`)
and Qt's `AxiomClient` (`bindings/axiom-qt/AxiomClient.cpp:392-490`) each implement
their own approval flow, tool completion, child-stream pumping, and pending-request
bookkeeping; raw C/C++ hosts have no approval path at all; Tauri has only tool
backfill (`crates/axiom-tauri/src/commands.rs:14-126`). The provider bridge
(`crates/axiom-runtime/src/bridge.rs:24-209`, `runtime.rs:352-373,743-752`)
already proves the ABI can host an asynchronous, bounded, cancellable callback
without holding locks across awaits, so the missing piece is an extension bridge
built the same way.

## Current surface asymmetry

Legend: **yes** = runtime-owned path reachable from this surface; **binding** =
implemented per binding on top of raw events/tool messages, not by the runtime;
**no** = absent today.

| Capability | Rust | C ABI | C++ (`axiom.hpp`) | Qt (`AxiomClient`) | Node (`axiom-napi`) | Tauri | Evidence (`file:line`) |
|---|---|---|---|---|---|---|---|
| Prompt sources (temporary per-turn system/user fragments) | yes | no | no | no | no | no | Rust: `crates/axiom-core/src/traits.rs:77-79`, `crates/axiom-runtime/src/extensions.rs:11`, `turn.rs:305-328`. ABI export list has only static `set_context`: `include/axiom/axiom.h:105-262,180`. |
| Turn hooks (`before_iteration`, `after_iteration`) | yes | no | no | no | no | no | Rust: `traits.rs:89-99`, `extensions.rs:24`, `turn.rs:480-491,705-719`. ABI: no hook symbol (`crates/axiom-capi/ABI.md:36-47`). |
| `on_tool_call` (argument rewrite, short-circuit `ToolOutput`) | yes | no | no | binding (approval only) | binding (approval only) | no | Rust: `turn.rs:998-1033`, `host.rs:111-146`. Approval is gated in `AxiomClient.cpp:429-482` and `control.ts:189-222`; neither rewrites arguments nor implements the hook ordering. |
| Tool providers (dynamic tools per turn) | yes | no | no | no | no | no | Rust: `traits.rs:83-85`, `extensions.rs:37`, `turn.rs:342-372`. ABI has static `axiom_tool_register` only (`include/axiom/axiom.h:209`, `bindings/axiom-napi/ts/index.ts:292-315`, `bindings/axiom-qt/AxiomClient.h:35`). |
| Custom session store (`with_store`, `restore_session`) | yes | no | no | no | no | no | Rust: `traits.rs:69-73`, `runtime.rs:249`, `runtime.rs:475`. ABI offers only export/create-with-`initial_messages` (`include/axiom/axiom.h:136,188`; Node `bindings/axiom-napi/ts/index.ts:253`, Qt `AxiomClient.h:50`, Tauri `commands.rs:109`). |
| Action metadata + approval policy | yes | no | no | binding | binding | no | Rust: `host.rs:18-198` (`ActionRisk` 18, `ApprovalRequest` 26, `ApprovalHandler` 46, `ApprovalPolicy` 52, `ApprovalHook` 67, hook impl 103-151, `register_approval_hook` 155). Binding reimplementations: `control.ts:7-55,176-243`, `AxiomClient.h:32-41,92-104`; docs admit "at their own level" (`docs/tools-and-extensions.md:125-129`). |
| Child-stream pumping | yes (runtime delivers child streams) | no | no | no (host subscribes manually) | binding | backend maps child ownership | Node: `control.ts:108-118,124-140`; Tauri: `crates/axiom-tauri/src/state.rs:290-295`; docs: `docs/embedding.md:285-288,316-317`. |
| Provider bridge (reference precedent for async host callbacks) | yes | yes | yes | yes | yes | backend consumer | Rust: `bridge.rs:24-209`, `runtime.rs:352-373,743-752`, `turn.rs:790-821`. ABI: `include/axiom/axiom.h:228-245`, `ABI.md:40-44`. C++: `include/axiom/axiom.hpp:406-427`. Qt: `AxiomClient.h:52-53`. Node: `bindings/axiom-napi/ts/index.ts:341-351`. |

The only host-controlled extension that crosses the ABI today is the provider
bridge; every other extension stops at the Rust boundary. The "binding" cells are
the duplicated implementations this design removes.

## Requirements

1. **Host-thread callbacks, never blocking the turn driver.** Hook executions are
   delivered to the host as data; the host runs its callback on its own thread or
   event loop and reports a result out-of-band. The runtime must never invoke host
   code while holding a lock and must never require the host to answer
   synchronously inside an event poll.
2. **Cancellable and bounded by turn cancellation.** Every hook wait is raced
   against the turn's cancellation token, exactly as `before_iteration`,
   `on_tool_call`, and `after_iteration` are today (`turn.rs:228-241,483-490,1000`).
   Cancelling the turn must terminate the wait without a host response.
3. **Frozen extension semantics preserved exactly.** Snapshotting at turn start,
   registration order, first-`Some` short-circuit, revalidation of parameters and
   tools after `before_iteration`, revalidation of arguments after `on_tool_call`,
   and "an extension's own `Err` terminates the turn" (`docs/tools-and-extensions.md:48-79`)
   must hold identically for host hooks and Rust hooks.
4. **Lossless, ordered delivery.** `hook.request` delivery and every resulting
   event share the session's `seq` space (allocated on write, no gaps), so the
   order relative to `tool.completed`, `provider.request`, and `turn.completed` is
   deterministic and replayable.
5. **No new locks across awaits or host code.** Short critical sections only
   (lookup/insert/remove in a pending map); the response channel is awaited outside
   any lock. This restates `AGENTS.md` §2.4 ("never hold locks across await points
   or host code").
6. **One ABI, three surfaces, one policy.** C, C++, Qt, Node, and Tauri all reach
   the same runtime-owned hook path; bindings only convert types, lifetimes, and
   threading and never re-derive the main loop or error dictionary (`AGENTS.md`
   §2.2 last bullet, §4.1 last bullet).
7. **Bounded memory and bridge-rule parity.** Pending hook requests are bounded
   with capacity derived from `event_capacity`; exceeding it yields
   `invalid_state` with message `hook_queue_full`; response completion is
   independent of data capacity; late or duplicate replies return `not_found`
   (`AGENTS.md` §2.4, `bridge.rs:53-101`).
8. **Additive within `abi_version = 1` and `schema_version = 1`.** No existing
   export, event, or error code changes meaning (`ABI.md:77-82`,
   `AGENTS.md` §2.5).
9. **Explicit policy for unanswered hooks.** The contract must state what happens
   when a host never answers and how the host is expected to recover, without
   introducing unbounded waits or hidden timeouts.

## Options considered

| Option | Summary | Pros | Cons | Effort | Verdict |
|---|---|---|---|---|---|
| **A. Generic host-hook bridge** (modeled on the provider bridge) | One registration call per hook kind, one `hook.request` event carrying `request_id` + kind + payload, one non-blocking `axiom_hook_respond`. | One ID/pending-map/error vocabulary covers all hook kinds; ordering reuses the lossless session event bus; cancellation, backpressure, and cleanup reuse existing machinery; new kinds are add-only; bindings convert only JSON. | Adds one event type to `events.v1.json`; hosts must treat `hook.request` like `tool.invocation_requested` (answer, never block the pump); a little more work in `turn.rs` adapters. | M | **Recommended.** |
| **B. Purpose-built ABI exports per capability** (`axiom_prompt_source_register`, `axiom_approval_resolve`, `axiom_hook_register`, …) | A separate request/response mechanism per trait or per capability. | Names read naturally in each language; a capability can land alone. | N parallel ID sets, pending maps, cancellation rules, and error dictionaries; approval policy, risk metadata, and validation are re-derived per export; each new trait multiplies the surface; C hosts integrate N mechanisms. | L | Rejected: violates requirement 6 and re-creates the duplication this spike exists to remove. |
| **C. Keep binding-level adapters, document only** | Node `ControlledSession` and Qt `AxiomClient` stay as the host-control implementations; document them as the pattern. | No runtime or ABI change; zero risk to frozen contracts. | Already three diverging implementations (`control.ts:176-243`, `AxiomClient.cpp:392-490`, Tauri missing); raw C/C++/Tauri hosts still cannot use approvals or dynamic context; semantics drift is structural. | S (docs only) | Rejected: the asymmetry is the problem, not a documentation gap. |
| **D. Dedicated hook-request queue** (`axiom_hook_poll` stream, separate from events) | Runtime→host hook requests go to a per-session queue drained by a second poll call; responses via `axiom_hook_respond`. | No new event type in `events.v1.json`; hook traffic does not appear in the event stream. | Hosts need a second pump per session and an ordering rule between the two rings; ordering guarantees relative to `tool.completed`/`turn.completed` become an explicit contract instead of the existing `seq` order; more ABI state (queue handles, close rules). | M | Rejected in favour of A; kept as reserve if maintainers veto a new event type. |

Recommendation: **A**, with the event envelope carrying hook requests and a
one-shot out-of-band response. It is the provider bridge's proven shape
(register-before-emit, bounded memory, independent completion, late replies
`not_found`) with one simplification: hooks return a single value instead of
streaming chunks.

## Recommended design

### Why this does not need a new channel type

The provider bridge is three separable mechanisms:

1. **Notification**: the runtime registers a pending entry, then emits
   `provider.request` into the session event stream (`turn.rs:790-812`), so the
   host learns the request in `seq` order with no polling loop.
2. **Bounded data channel**: `mpsc::channel(capacity)` per request for streamed
   chunks, with non-blocking `try_send` (`bridge.rs:34,69-82`).
3. **Independent completion signal**: a `oneshot::Sender` awaited separately from
   the data channel so `finish` staging and completion do not depend on data
   capacity (`bridge.rs:16,35,114-209`).

A hook callback has no streamed data: it returns one value. It therefore reuses
(1) for delivery and (3) for the reply, and needs no bounded data channel and no
new channel type. "Hook queue" in the bridge-rule sense is the bounded pending
table described below.

### Wire protocol

**IDs.** Two new runtime-global, instance-unique ID kinds allocated from new
`AtomicU64` counters on `RuntimeInner` (alongside `next_request_id`,
`runtime.rs:88`):

- `HookId` (`hook_id`): identifies a registered host hook; used for ordering and
  unregistration.
- `HookRequestId` (`request_id`): identifies one host callback invocation (one
  `hook.request` event and its one-shot reply).

Both are positive `u64`; values exceeding `9007199254740991` are rejected at
registration/emit time with `invalid_argument` (via the existing
`check_wire_id` helper used at `runtime.rs:479`), per `AGENTS.md` §2.3.

**New ABI exports** (appended to `include/axiom/axiom.h` by cbindgen,
documented in `crates/axiom-capi/ABI.md`):

| Function | JSON inputs/outputs | Errors |
|---|---|---|
| `int32_t axiom_hook_register(axiom_runtime_t *runtime, const char *hook_config_json, uint64_t *out_hook_id)` | `hook_config_json`: `HookConfig`; `out_hook_id` reset to `0` before validation. | `invalid_argument` (malformed JSON, unknown field, unknown kind, `approval_policy` on a non-`on_tool_call` kind, empty/oversized strings); `invalid_state` (`runtime is shut down`). |
| `int32_t axiom_hook_unregister(axiom_runtime_t *runtime, uint64_t hook_id)` | none | `not_found` (unknown/already removed); `invalid_argument` (`hook_id = 0`); `invalid_state` (`runtime is shut down`). |
| `int32_t axiom_hook_respond(axiom_runtime_t *runtime, uint64_t request_id, const char *response_json)` | `response_json`: `HookResponse` (must be a JSON object). | `invalid_argument` (`request_id = 0`, `NULL`, malformed JSON, wrong shape for the request's kind — the request stays pending); `not_found` (unknown, expired, cancelled, or duplicate `request_id`); `invalid_state` (`runtime is shut down`). |
| `int32_t axiom_action_register(axiom_runtime_t *runtime, const char *action_json)` | `action_json`: `ActionConfig`. Registers the host tool (`axiom_tool_register` semantics) and its approval metadata atomically; on metadata rejection the tool registration is rolled back (`host.rs:166-180`). | `invalid_argument` (invalid spec/title/risk, duplicate tool or action name); `invalid_state` (shut down). |
| `int32_t axiom_action_unregister(axiom_runtime_t *runtime, const char *name)` | none. Removes the action metadata and unregisters the host tool. | `invalid_argument` (empty name); `not_found`; `invalid_state` (shut down). |

`axiom_hook_unregister` takes effect for the next turn snapshot (extensions are
snapshotted at turn start, `turn.rs:274-289`); already-issued `hook.request`
events remain answerable.

No `axiom_hook_poll` and no hook stream handle: requests arrive on the existing
session event stream.

**`HookConfig`** (new `$def` in `schema/config.v1.json`, `deny_unknown_fields`):

```json
{
  "kind": "prompt_source",
  "approval_policy": { "auto_allow": ["read"] }
}
```

- `kind`: `"prompt_source" | "before_iteration" | "on_tool_call" | "after_iteration" | "tool_provider"`.
- `approval_policy`: optional; only for `kind = "on_tool_call"`. Presence means the
  registration installs an internal `ApprovalHook` (the runtime's
  `host.rs:67-151` semantics: risk metadata, `auto_allow` default `["read"]`,
  unregistered tools pass through, denied → failed `ToolOutput`
  `permission_denied` / `"denied by user"` emitted as `tool.completed` without
  executing) whose `ApprovalHandler` is this bridge hook. The request returned to
  the host is the approval prompt (see payload below); allow = `{"result":{}}`
  (no short-circuit), deny = `{"result":{"output":{...}}}`.
- Registration order within each trait list (`prompt_sources`, `turn_hooks`,
  `tool_providers`) is the order of `axiom_hook_register` calls; each
  registration inserts exactly one trait object into the matching list.

**`ActionConfig`** (new `$def` in `schema/config.v1.json`):

```json
{
  "tool": { "name": "write_note", "description": "...", "parameters": { "type": "object", ... } },
  "title": "Write note",
  "risk": "write"
}
```

`risk` is `"read" | "write" | "destructive"`; a blank `title` falls back to the
tool name (`host.rs:91-95`). The tool itself executes through the existing host
path (`tool.invocation_requested` → `axiom_tool_complete`,
`include/axiom/axiom.h:220`, `turn.rs:1180-1231`).

**Runtime→host: `hook.request` event** (new variant of the event `type` union;
`data` shape below; `session_id`/`turn_id` come from the envelope):

```json
{
  "hook_id": 3,
  "request_id": 11,
  "kind": "on_tool_call",
  "payload": { ... }
}
```

| `kind` | `payload` | JSON types (existing `$defs`, reused by reference) |
|---|---|---|
| `prompt_source` | `{}` | Context is the envelope's `session_id`, `turn_id`, plus `iteration` absent (turn-scoped, once per turn). |
| `tool_provider` | `{}` | Turn-scoped, once per turn. |
| `before_iteration` | `{"iteration": 1, "request": ChatRequest}` | `ChatRequest` (which contains `Message`, `ToolSpec`, `GenerationParams`) |
| `on_tool_call` (plain) | `{"call": ToolCall}` | `ToolCall` (`id`, `name`, `arguments`) |
| `on_tool_call` (with `approval_policy`, approval prompt released by the internal `ApprovalHook`) | `{"call": ToolCall, "approval": {"title": string, "risk": "read"\|"write"\|"destructive"}}` | `ToolCall` |
| `after_iteration` | `{"iteration": 1, "messages": [Message]}` | `Message` (assistant message first, then ordered tool results) |

`invocation_id` and `tool_call_id` for `on_tool_call` are in the envelope's turn
scope plus `payload.invocation_id` / `payload.call.id` — to keep the payload
structurally identical to the Rust hook call, define the `on_tool_call` payload
as `{"invocation_id": u64, "tool_call_id": string, "call": ToolCall, "approval"?: {...}}`.

The event `type` name is `"hook.request"` (underscore, single word bucket like
`tool.invocation_requested`); new `$defs` `HookRequestData`, `HookKind`, and the
payload union are added to `schema/events.v1.json`; nested data types are the
existing `Message`, `ToolCall`, `ToolSpec`, `ChatRequest`, `GenerationParams`
definitions already present in that schema.

**Host→runtime: `HookResponse`** (new `$def` in `schema/config.v1.json`, used by
`axiom_hook_respond`):

```json
{ "result": { ... } }
```

or

```json
{ "error": { "code": "invalid_argument", "message": "..." } }
```

Exactly one of `result`/`error` must be present (`AxiomError` is the existing
`$def`; unknown fields rejected). Per-kind `result`:

| `kind` | `result` | Semantics |
|---|---|---|
| `prompt_source` | `{"fragments": [Message]}` | Only plain `system`/`user` text fragments; validated exactly as `turn.rs:310-328`. Empty list = no fragments. |
| `tool_provider` | `{"tools": [ToolSpec]}` | Dynamic tool specs for this turn; compiled and duplicate-checked like `turn.rs:347-362`; then filtered by the profile's tool list (`turn.rs:363-372`). |
| `before_iteration` | `{"params"?: GenerationParams, "model"?: string, "tools"?: [ToolSpec]}` | Delta against the request that was sent; omitted fields are unchanged. `tools`, when present, replaces the tool list and may only filter: every entry must be an exact, unchanged spec from the session's allowed set (`turn.rs:500-519`). |
| `on_tool_call` | `{"arguments"?: object, "output"?: ToolOutput}` | `arguments` replaces `call.arguments` and is revalidated at `turn.rs:1034`; `output` (present) is the `Some(ToolOutput)` short-circuit (`turn.rs:1005-1033`). The response has no `id`/`name` field, so the call's id/name cannot change over the bridge. |
| `after_iteration` | `{}` | Acknowledge only. |

Call flow for one callback:

1. Turn driver reaches a hook call site (`turn.rs:306,343,485,713,1000`).
2. Bridge adapter allocates `request_id`, inserts the pending entry (bounded
   table, see below) with a `oneshot::Sender<HookResponse>`, then emits the
   `hook.request` event with `emit_turn_event(..., Some(cancel))` (the
   `provider.request` pattern at `turn.rs:796-812`).
3. Host event pump receives `hook.request`, hands the payload to its own
   thread/task, and keeps pumping events.
4. Host answers with `axiom_hook_respond(runtime, request_id, response_json)`.
   The runtime validates structure under the pending-map lock, removes the entry,
   and sends the parsed `Value` on the oneshot (non-blocking).
5. Turn driver awaits the oneshot inside `with_cancel` (`turn.rs:228-241`).
   On response it runs the same validation/conversion as the Rust hook
   (`docs/tools-and-extensions.md:55-79`); on cancel it returns
   `TurnEnd::Cancelled`; on cleanup the entry is removed (see below).

**Unanswered-hook policy.** There is no implicit default response: the runtime
never fabricates fragments, tool lists, or an allow/deny decision for a registered
host hook. A host must register only hook kinds its event pump will answer, and
binding wrappers must answer with an error (or deny, for approvals) on teardown
rather than dropping the request. Because some hooks are not user-driven
(`prompt_source`, `tool_provider`, `before_iteration`, `after_iteration`), the
escape hatches are the turn's cancellation token (`axiom_session_cancel`) and
runtime shutdown (`axiom_runtime_shutdown`), both of which unblock the wait and
remove the pending entry; no hook has a hidden timeout (an opt-in timeout is open
question 4).

### Turn-lifecycle semantics

The `hook.request` events interleave with the existing event stream as follows
(`turn.rs` line references are the native hook call sites):

```text
turn.started
  hook.request(prompt_source)*            # turn.rs:305-308, once per turn per source
  hook.request(tool_provider)*            # turn.rs:342-346, once per turn per provider
loop:
  iteration.started
  hook.request(before_iteration)*         # turn.rs:480-491, each iteration; not on retries
  provider.request | streaming events | message.completed
  hook.request(on_tool_call)* per call    # turn.rs:998-1014, in call order
    → (short-circuit) tool.completed without host execution, or tool.invocation_requested/tool.completed
  hook.request(after_iteration)*          # turn.rs:681-696, 705-719
turn.completed | turn.failed | turn.cancelled
```

Per kind, what the host receives, what it may change, and what errors do:

- **`prompt_source`** — Runs once per turn after the snapshot and before the
  first iteration; the host receives `{}` (context: envelope ids). It may return
  `system`/`user` text fragments only (no `tool_calls`, `tool_call_id`, or
  `anthropic_blocks`; `turn.rs:311-318`), message shape checked (`turn.rs:320-322`).
  System fragments follow the profile prompt and session context; user fragments
  precede the turn input; nothing is persisted (`turn.rs:330-337`,
  `docs/tools-and-extensions.md:55-58`). A malformed fragment fails the turn with
  `invalid_argument`; an `{"error": ...}` response terminates the turn with that
  error (`code: "cancelled"` cancels, per `turn.rs:237`).
- **`tool_provider`** — Runs once per turn after prompt sources and before the
  profile filter. Returned specs must be valid tool schemas (compiled at turn
  start) and must not duplicate static, earlier-provider, or later-provider names;
  duplicates or invalid specs fail the turn with `invalid_argument`
  (`turn.rs:347-362`, `docs/tools-and-extensions.md:59-61`). Returned tools are
  turn-scoped host tools executed through `tool.invocation_requested` +
  `axiom_tool_complete` (`turn.rs:1180-1231`). Implementation note: the bridge
  provider yields internally host-backed tools (the `ToolKind::Host` execution
  path of `turn.rs:1180`) instead of Rust closures; this is an internal adapter
  change, not a new ABI surface.
- **`before_iteration`** — Runs after the iteration's `ChatRequest` is built
  (`turn.rs:467-472`) and before provider selection (`turn.rs:521-524`). The host
  receives the full `ChatRequest`. It may change `params`, `model`, and filter
  `tools` via the delta response; afterwards parameters and model are revalidated
  and every tool must be an exact unchanged allowed spec (`turn.rs:492-519`),
  failing the turn with `invalid_argument` otherwise. It reruns every iteration;
  provider retries reuse the already-mutated request without rerunning hooks
  (`turn.rs:480-491` is outside the retry loop at `528`, matching
  `docs/tools-and-extensions.md:62-66` and `AGENTS.md` §2.4).
- **`on_tool_call`** — Runs per call in call order after the profile
  authorization lookup (`turn.rs:977-994`); unauthorized or unknown tools become
  failed `ToolOutput` without consulting hooks. The host receives the call with
  `invocation_id`/`tool_call_id`; arguments may be replaced and revalidated
  (`turn.rs:1034-1046`: arguments no longer matching the schema become a failed
  `ToolOutput` `invalid_argument` and the loop continues, the tool is not
  executed). An `output` response short-circuits all later hooks and tool
  execution; the output is validated (invalid → turn fails with `internal`,
  `turn.rs:1006-1010`) and `tool.completed` is emitted without
  `tool.invocation_requested` (`turn.rs:1020-1033`). The first short-circuit wins
  (`docs/tools-and-extensions.md:67-72`). For an approval-enabled registration the
  request is produced by the internal `ApprovalHook` (same ordering slot); allow
  returns `{"result":{}}`, deny returns a `permission_denied` `ToolOutput`, and an
  `{"error": ...}` response terminates the turn exactly like
  `ApprovalHandler::approve` returning `Err` (`host.rs:126-145`,
  `docs/tools-and-extensions.md` Actions and approvals).
- **`after_iteration`** — Runs in registration order after the tool phase with
  `[assistant message, ordered tool results]`, or `[assistant message]` when
  there were no tool calls (`turn.rs:681-696`, `turn.rs:705-719`). The host
  receives those messages read-only and may only return `{}` or an error; an
  error terminates the turn before the terminal event (`docs/tools-and-extensions.md:73-76`).

No hook callback may run while the runtime holds a session, bus, tools, or
extensions lock: hooks are snapshotted into owned vectors at turn start
(`turn.rs:275-289`), and the pending map is touched only to insert the entry
before emission and to remove it on response/cleanup.

### Ordering, backpressure, and cancellation

**Rules.**

1. **The host's event pump must never synchronously wait on a hook response.**
   On `hook.request`, dispatch and return to polling; answer from the UI thread
   or a worker. Blocking the pump on a response deadlocks against the event bus
   (rule 2) and against events the response depends on (`tool.invocation_requested`
   behind a `hook.request`).
2. **Event-bus backpressure is pause-production, never loss.** `hook.request` is
   emitted with `emit_turn_event`, which waits for unread space before the driver
   continues (`turn.rs:811-815` for the provider precedent; `AGENTS.md` §2.4 Event
   Bus and Backpressure). If the pump is running, the queue drains; if the host
   stops pulling events, the turn pauses rather than dropping events or answers.
3. **The runtime can always cancel a pending hook request.** The wait races the
   turn's `CancellationToken` (`with_cancel`, `turn.rs:228-241`); the pending map
   entry is removed by the existing per-turn cleanup
   (`cleanup_turn_state_silent`, `runtime.rs:180-216`, called from
   `invocation.rs:118,164`); the entry is added to that function next to
   `remove_turn_bridge_requests` (`runtime.rs:215`). A response arriving after
   cancellation gets `not_found` and cannot mutate turn state.
4. **Pending hook table is bounded.** `HashMap<HookRequestId, PendingHookRequest>`
   is capped at `config.event_capacity` entries (default 4096). Registration is
   non-blocking and tries to insert; if `len() >= event_capacity`, the hook call
   fails the turn with `invalid_state` and message `hook_queue_full`. Unlike
   `provider_emit`, the host is not the producer of hook deliveries, so the
   full-queue error is reported to the turn (visible as `turn.failed`), not to
   `axiom_hook_respond`; the host acts on it by answering or cancelling pending
   requests. This preserves the bridge's bounded-memory rule and the named
   `*_queue_full` vocabulary (`bridge.rs:76-78`).
5. **The response slot is one-shot and capacity-independent.** The reply is a
   single value on a `oneshot::channel`; its delivery does not depend on event
   capacity, chunk capacity, or `tool_concurrency`. One response per `request_id`;
   the entry is removed on the first accepted response, so a duplicate is
   `not_found` (`bridge.rs:90-96` precedent).
6. **`axiom_hook_respond` is non-blocking and never calls host code.** It locks
   the pending map, validates structure, removes the entry, sends on the oneshot,
   and returns. No awaits, no callbacks, no lock held across a user call.

**Deadlock analysis.** (all candidates)

| Candidate | Why it cannot deadlock (or the rule that prevents it) |
|---|---|
| Session event queue full while emitting `hook.request` | Turn pauses in `emit_turn_event` waiting for unread space; the host pump is free to drain events (rule 1). No lock is held while paused. |
| Session event queue full while emitting `tool.invocation_requested` after an `on_tool_call` hook | Same pause-production behavior as today (`turn.rs:1198-1205`); the host pump drains. |
| Provider bridge queue full (`provider_queue_full`) while a hook request is pending | The host's bridge-emit retry loop must yield to the event pump between retries; the hook request is answered on a different path. No shared lock between `bridge` map and pending hook map is held across calls. |
| Pending hook table full | The runtime does not wait: registration fails fast with `invalid_state`/`hook_queue_full` and the turn fails; memory stays bounded. |
| Host never answers a `hook.request` | Turn waits until `axiom_session_cancel` or `axiom_runtime_shutdown`; cleanup removes the entry; no timeout and no turn-driver lock held, so cancellation always completes. |
| Host responds while turn driver is mid-validation on the same turn | Response handling only touches the pending map and oneshot channel; hook validation runs in the driver after it receives the value. No lock is shared across the await. |
| Host calls `axiom_hook_respond` reentrantly from a log callback | Forbidden by the log-callback contract (`ABI.md:71-74`: no reentry); even if it happened, `respond` does not call the sink or hold the session lock. |
| `on_tool_call` hooks for concurrent tool calls (`tool_concurrency > 1`) | `on_tool_call` hooks run sequentially in the preparation loop (`turn.rs:957-1055`) before any tool executes (`turn.rs:1057-1067`); at most one pending hook request per turn at a time. Across sessions, requests are independent entries keyed by `request_id`. |

**Ordering guarantees.** All hook-related and turn events are written to the same
per-session sequence (`seq` allocated only on write, `AGENTS.md` §2.4):

- `hook.request` is emitted before the runtime awaits its answer, and no event
  that depends on the answer is emitted before the answer:
  `tool.completed` (short-circuit or executed) is emitted only after all
  `on_tool_call` hooks for the call return (`turn.rs:1020-1033,1037-1046`);
  `provider.request` is emitted only after `before_iteration` hooks return
  (`turn.rs:480-491` vs `806-812`); `turn.completed`/`turn.failed` are emitted
  only after `after_iteration` hooks return (`turn.rs:681-696`), so
  `hook.request` always precedes the terminal event, and the terminal event is
  always last.
- `hook_responded` events are not emitted; the response itself is out-of-band.
  Hosts that need an audit trail can log their own decision when they respond.
- No hook call runs between `message.completed` (`turn.rs:672-678`) and its
  `on_tool_call`/`after_iteration` requests.

### Error and failure modes

| Failure | Returned error / code | Turn effect |
|---|---|---|
| `axiom_hook_register` / `axiom_action_register` / `axiom_action_unregister` malformed JSON, unknown field, invalid kind/risk/spec, empty name | `invalid_argument` | No hook/action installed; next turn unchanged. |
| Registration or respond while runtime shut down | `invalid_state` (`runtime is shut down`) | No effect; runtime is draining. |
| `axiom_hook_respond` with `NULL`, non-object, malformed JSON, unknown field, both or neither of `result`/`error`, result shape not matching the kind | `invalid_argument` (entry **stays pending**) | Turn continues waiting; host may resend a corrected response. |
| `{"error": AxiomError}` response with a code other than `cancelled` | `0` from `axiom_hook_respond`; the hook returns that `Err` | Turn fails with that error (`turn.failed`); staged history discarded, cleanup removes pending entries (`docs/tools-and-extensions.md:77-78`). |
| `{"error": {"code": "cancelled", ...}}` response | `0`; `with_cancel` maps `cancelled` to `TurnEnd::Cancelled` (`turn.rs:237`) | Turn cancelled: cancellation-form `tool.completed`s and one `turn.cancelled`, no second model request. |
| Semantic revalidation failure (invalid fragment; modified/added/disallowed tool spec in `before_iteration`; invalid short-circuit `ToolOutput`) | Hook returns `Err` | Turn fails: `invalid_argument` (fragment/tool spec, `turn.rs:311-318,504-518`) or `internal` (invalid output, `turn.rs:1006-1010`). |
| `on_tool_call` arguments no longer match the tool schema after mutation | Not a hook error: failed `ToolOutput` (`invalid_argument`) | `tool.completed` with that failure is emitted, tool not executed, loop continues (`turn.rs:1034-1046`). |
| Wrong hook `request_id`, unknown ID, or `request_id = 0` | `not_found` (`request_id = 0` → `invalid_argument`) | None. |
| Duplicate response for an already-answered `request_id` | `not_found` (`hook request not found`) | None; first response stands. |
| Late response after turn cancelled/failed or runtime shutdown | `not_found` | None; entry was removed by cleanup (`runtime.rs:180-216`). |
| Pending hook table at `event_capacity` | Turn fails with `invalid_state` (`hook_queue_full`); host sees `turn.failed` | Turn fails; host must answer/cancel pending prompts. |
| Host never answers (no cancel) | No error while waiting | Turn stalls in the hook await; cancellation (`axiom_session_cancel`) or shutdown is the only escape; `axiom_session_cancel` returns `0` and the turn proceeds to cancelled. |
| Event bus full while emitting `hook.request` | No error; pause production | Turn resumes when the host drains events. |
| Process exits / host library unloads with pending hook requests | n/a | Turn cannot complete; shutdown/cancel path is mandatory before unload (`ABI.md:65-67`). |

## Compatibility and versioning

**Additive within `abi_version = 1` and `schema_version = 1`.** Reasoning:

- **ABI**: five new exports (`axiom_hook_register`, `axiom_hook_unregister`,
  `axiom_hook_respond`, `axiom_action_register`, `axiom_action_unregister`); no
  existing symbol, signature, error code, or memory-ownership rule changes.
  `ABI.md:77-82` and `AGENTS.md` §2.5 define compatibility by additivity; the
  precedent is `axiom_session_set_context` added in the batch (`axiom.h:180`).
  `axiom.h` is regenerated by cbindgen and compared byte-for-byte in CI
  (`AGENTS.md` §2.5).
- **Event wire**: one new event `type` value, `hook.request`, plus its `data`
  shape. It is emitted only for hosts that called `axiom_hook_register`, which
  requires the new exports; an old host on a new library never registers a host
  hook and therefore never sees it. A new host on an old library fails to load
  the symbols. New event types and additive fields within a schema version are
  compatible per `AGENTS.md` §2.2 ("Tolerate new fields added within the same
  schema version when reading events") and `AGENTS.md` §2.3; the event payload
  reuses existing `$defs` (`ChatRequest`, `ToolCall`, `Message`, `ToolSpec`,
  `ToolOutput`, `GenerationParams`, `AxiomError`) rather than defining a second
  schema. Consumers that exhaustively match event types (Node `bindings/axiom-napi/ts/events.ts:120-144`
  union, Rust `EventKind`, contract runner `crates/axiom-runtime/src/contract.rs`)
  must add the variant in the implementation commit.
- **No frozen decision conflicts.** None of the 12 decisions (`AGENTS.md` §2.1)
  constrains extension registration; decision 8 only restricts built-in providers,
  and the provider bridge already exists alongside it. Extension ordering,
  snapshotting, and bridge rules are in §2.4 text, not frozen decisions.
- `schema/config.v1.json` gains `HookConfig`, `ActionConfig`, `HookResponse`,
  `HookKind`, and payload/result `$defs`; `schema/events.v1.json` gains
  `hook.request` and `HookRequestData`; both stay `$schema`-generated by
  `export_schema --check` (`AGENTS.md` §2.3).

**`AGENTS.md` amendments required by the implementation** (proposal text lives
here; do not apply during this spike):

| Location | Amendment |
|---|---|
| `AGENTS.md` §2.3 "Event envelope" table | Add row `hook.request` → `hook_id, request_id, kind, payload (...)`; note payload types reuse §2.3 wire types. |
| `AGENTS.md` §2.4 "Extension Points and Provider Bridge" | State that host hooks are snapshotted at turn start in registration order, delivered as `hook.request`, answered by `axiom_hook_respond`; pending requests bounded by `event_capacity` (`hook_queue_full`); late/duplicate replies `not_found`; cancellation removes pending requests; the host's event pump must not block on a hook response. |
| `AGENTS.md` §2.4 "Tools and Invocations" / "Actions and approvals" wording | Note action metadata registrable over the ABI (`axiom_action_register`) and that approval prompts travel as `on_tool_call` `hook.request`s. |
| `AGENTS.md` §2.5 export list | Add the five `axiom_hook_*` / `axiom_action_*` symbols to the enumerated set. |
| `crates/axiom-capi/ABI.md` "Symbols" (§36-47) and "Compatibility" | Document the five exports, JSON inputs/outputs, `hook_queue_full`, `hook.request` delivery, and that `axiom_hook_respond` validates before consuming. |
| `include/axiom/axiom.h` | Regenerate via cbindgen (never edit by hand, `AGENTS.md` §2.5). |
| `docs/tools-and-extensions.md:80-129` | Replace "Host bindings offer the same flow at their own level" with the ABI mechanism; keep Node/Qt as thin wrappers. |
| `docs/embedding.md` (C ABI/Qt/Node/Tauri sections) | Add hook registration/response examples and the "do not block the event pump" rule. |
| `AGENTS.md` §6 | No change; this file is deleted when the implementation lands. |

## Binding mapping

All surfaces map onto the four/five new exports; each binding only converts
types/threading (`AGENTS.md` §4.1).

- **C ABI (raw)** — call `axiom_hook_register` with a `HookConfig` JSON string;
  poll events with `axiom_stream_poll`; on `type == "hook.request"`, dispatch the
  payload to host logic (UI thread, worker, etc.) and answer with
  `axiom_hook_respond(runtime, request_id, response_json)`. Callback failures map
  to `{"error": AxiomError}`; queue-full is observed as `turn.failed` with
  `invalid_state`/`hook_queue_full`.
- **C++ `axiom.hpp`** — new `Runtime` methods following the prefix-removal rule
  (`AGENTS.md` §4.3): `hook_register(const std::string& config_json) -> Result<uint64_t>`,
  `hook_unregister(uint64_t hook_id) -> Result<void>`,
  `hook_respond(uint64_t request_id, const std::string& response_json) -> Result<void>`,
  `action_register(const std::string& action_json) -> Result<void>`,
  `action_unregister(const std::string& name) -> Result<void>`; mirror the
  `provider_*` wrapper style at `include/axiom/axiom.hpp:406-427`. No new
  threading; hosts keep the "answer outside the poll loop" rule.
- **Qt `AxiomClient`** — add `registerHook(const QString& config_json)` /
  `unregisterHook(quint64 hook_id)` plus a queued signal
  `hookRequested(quint64 request_id, const QString& kind, const QJsonObject& payload)`
  and `respondHook(quint64 request_id, const QJsonObject& response)`. The worker
  pool (`AxiomClient.h:116`) may run plain handlers, but approval prompts and
  argument mutations must answer asynchronously; the GUI thread never blocks.
  `denyApprovalsForSession`/`denyAllApprovals` (`AxiomClient.cpp:207-245`,
  `AxiomClient.h:89-90`) become "answer every still-pending approval request
  with a deny `ToolOutput`", tracked by `request_id` rather than by a custom
  `PendingApproval` mutex/condition variable.
- **Node `AgentRuntime`/TS** — add `registerHook(config) -> Promise<number>`,
  `unregisterHook(hookId)`, `hookRespond(requestId, response)` to
  `AgentRuntime` (`bindings/axiom-napi/ts/index.ts:258-360`), backed by napi
  exports in `bindings/axiom-napi/src/lib.rs` (alongside
  `provider_register_bridge` / `provider_emit` / `provider_complete` at
  `bindings/axiom-napi/src/lib.rs:463-495`). Add `HookRequestData` to
  `bindings/axiom-napi/ts/events.ts:120-144`. The event iterator already runs on the JS thread; the
  host's `hookRespond` call is an ordinary Promise and never blocks the iterator.
- **Tauri commands + `AgentState`** — Tauri embeds `axiom-runtime` directly
  (`AGENTS.md` §2.5), so the Rust `host.rs` traits remain available; for the
  frontend, add commands `axiom_hook_register`, `axiom_hook_unregister`,
  `axiom_hook_respond` (window-ownership checked like
  `axiom_complete_tool`, `commands.rs:96-105`) and forward `hook.request` through
  the existing subscription channel (`state.rs:200`). `AgentState` gains a
  window-ownership map for hook requests, mirroring `pending` for tool
  invocations (`state.rs:296-307`). Because Tauri is in-process Rust, phase 1 can
  alternatively register `host.rs` hooks directly and defer the commands; the
  command surface is the portable option.

Existing binding-level code that becomes redundant once the runtime owns the
hooks is listed in the next section.

## Migration of existing binding-level host control

Concrete functions and files to replace or reduce, per surface. The UI-facing
`ActionRegistry` convenience (`bindings/axiom-napi/ts/control.ts:41-55`) may stay
as a thin wrapper (a map from name to title/risk/handler metadata) once the
approval decision, tool completion, and pending-request bookkeeping are owned by
the runtime; what must not stay is its policy logic.

| Surface | Deletable / reducible | Replaced by |
|---|---|---|
| Node | `ControlledSession` approval wait/deny logic (`control.ts:189-222`), tool-invocation backfill (`control.ts:167-188,239-243`), child pumps (`control.ts:108-118,124-140`), outcome tracking (`control.ts:142-165,262-276`), close bookkeeping (`control.ts:286-314`) — reduced to a thin event-listener/`run()` convenience, or the whole class if hosts use `AgentRuntime` directly. `registerAction` (`index.ts:317-334`) and `unregisterAction` (`336-339`) stay as thin wrappers over `action_register`/`action_unregister` plus the JS handler via the existing `registerHostTool`/`completeTool` path. | `axiom_hook_*` / `axiom_action_*`; for the JS handler itself keep `registerTool` (`index.ts:292-307`) which already dispatches through `tool.invocation_requested`. |
| Qt | `PendingApproval` maps, mutex, condition variable, `resolvePendingApproval`, `denyApprovalsForSession`, `denyAllApprovals` (`AxiomClient.h:88-90,97-104,113-115`; `AxiomClient.cpp:186-245`), and the worker-pool approval branch in `handleToolInvocation` (`AxiomClient.cpp:429-482`). `registerAction` (`AxiomClient.cpp:154-179`) stays as a thin wrapper over `action_register`, or is reimplemented as `registerHostTool` + `action_register`; `setInteractiveApproval`/`resolveApproval`/`approvalRequested` become `hookRequested`/`respondHook` aliases or are removed in v1 if no host uses them yet. | `hook.request` delivery + `axiom_hook_respond`; the runtime emits the `permission_denied` `ToolOutput` and writes it to history. |
| Tauri | Nothing duplicated in code today (`commands.rs:14-126` has no approval); no code deletion, only additions (`AgentState` hook bookkeeping). | new hook commands / `host.rs`. |
| C / C++ | Nothing to delete (no approval path exists). | new exports / wrappers. |

**Compatibility note for hosts using the current binding APIs.** Node
`createControlledSession`, `registerAction`, `options.approval`, and
`options.autoAllow` keep their signatures during the migration; internally they
register `action_register` + an `on_tool_call` approval-policy hook. Two behavior
details must be preserved by the wrapper: a thrown/rejected JS approval handler
must answer deny (a `permission_denied` `"denied by user"` output, as
`control.ts:212-219` does today) rather than a hook `error`, because a hook `error`
terminates the turn (`docs/tools-and-extensions.md:77-78`) where today the model
sees the denial and can correct; Qt's `setInteractiveApproval(false)` path today
denies with `"approval required"` (`AxiomClient.cpp:435-438`) while
`ApprovalPolicy` denies with `"denied by user"` (`host.rs:141-144`) — the Qt
wrapper should either respond with the existing message through a plain
`on_tool_call` hook or accept and document the unified message. Handler exceptions
in the JS action execution (`control.ts:224-238`) continue to become `internal`
failed `ToolOutput`s through the existing `registerTool` path
(`index.ts:292-307`), unchanged. Docs that describe the current binding flow
(`docs/embedding.md:269-308`, `docs/tools-and-extensions.md:125-129`) are updated
in the implementation commit, not here.

## Test and contract-vector strategy

**New/extended Rust tests** (deterministic, no network):

- `crates/axiom-runtime/tests/hooks.rs` (new; extend `extensions.rs` / `host.rs`
  only if a scenario fits an existing harness):
  - *Parity*: for one scripted turn (prompt source returning a system fragment,
    `before_iteration` filtering one tool and changing `temperature`,
    `on_tool_call` rewriting arguments, `after_iteration` acking), assert the
    host-hook bridge produces the same normalized events and history as an
    equivalent native Rust `PromptSource`/`TurnHook` (mirroring the scripted
    harness in `crates/axiom-runtime/tests/extensions.rs:165` and `crates/axiom-runtime/tests/host.rs:122`).
  - *Short-circuit*: two `on_tool_call` hooks, first returns a `ToolOutput`; assert
    the second never receives a request, no `tool.invocation_requested` is
    emitted, `tool.completed` carries the output, and an invalid output fails the
    turn with `internal`.
  - *Hook never answers + cancel*: send `hook.request`, never respond, call
    `session.cancel`; assert cancellation-form `tool.completed` (if in tool phase),
    one `turn.cancelled`, no model request, and a late `hook_respond` returns
    `not_found`; mirror `crates/axiom-runtime/tests/host.rs:350` (`approval_wait_is_cancelled`).
  - *Backpressure*: configure `event_capacity = 2`, subscribe, do not poll; assert
    the turn pauses before the `hook.request` is emitted, then drain and observe
    the request in order; mirror `crates/axiom-runtime/tests/bridge.rs:93`
    (`full_queue_returns_provider_queue_full_and_recovers_in_order`).
  - *`hook_queue_full`*: with `event_capacity = 1`, leave one pending request
    unanswered in session A and start a second turn in session B that reaches a
    hook; assert `turn.failed` with `invalid_state` / `hook_queue_full` on B
    while A's request stays answerable.
  - *Respond validation*: malformed JSON, wrong kind payload, both `result` and
    `error`, and duplicate reply — assert `invalid_argument` keeps the request
    pending (then a corrected reply succeeds), duplicate returns `not_found`.
  - *Error response*: `{"error":{"code":"invalid_argument",...}}` on
    `before_iteration` → `turn.failed`, no staged history, `export_messages`
    unchanged.
  - *Unregister/shutdown*: `hook_unregister` stops future turns; a pending
    request survives unregister; `runtime.shutdown()` cancels the turn and removes
    the pending entry; respond afterwards returns `not_found`.
  - *Approval*: `action_register` + `on_tool_call` with `approval_policy`: allow
    executes the host tool; deny emits `permission_denied` `"denied by user"` and
    writes it to history; `auto_allow: ["read"]` default lets `read` actions pass
    without a hook request; unregistered host tools pass through (mirror
    `crates/axiom-runtime/tests/host.rs:122-291`).
- `crates/axiom-core` schema tests: `export_schema --check` covers the new
  `$defs` and `hook.request`; add a round-trip test for `HookRequestData` and
  reject malformed `hook.request` payloads in `crates/axiom-core/tests/contracts.rs`.
- `crates/axiom-capi` tests (`lib.rs` tests / new cases in the existing FFI
  suite): every new export under `catch_unwind`, out parameter reset to `0` before
  validation, `NULL` pointers, non-object JSON, unknown fields, shutdown state,
  `hook_queue_full` mapping, and string lifetime rules (`ABI.md:55-67`).
  `tests/c/smoke.c` adds a minimal C host path: register a `prompt_source` hook,
  poll `hook.request`, respond, complete the turn. `tests/cpp/parity.cpp` and
  `tests/cpp/raii_test.cpp` cover the new `axiom.hpp` wrappers, and
  `tests/qt/qt_action_test.cpp` covers `hookRequested`/`respondHook` (and the
  deprecated action aliases) once the Qt wrapper lands.

**Contract vectors** (`tests/contracts/*.json`, unified structure per
`AGENTS.md` §3.3; driven by `crates/axiom-runtime/src/contract.rs` / the
`contract_runner` example for Rust, the Node parity driver, and `cpp_parity`):

- Extend the vector format with two optional top-level fields:
  `"hooks": [HookConfig, ...]` and `"actions": [ActionConfig, ...]` (registered
  after the bridge and before session creation, like `"tools"`), and one new step
  op `{"op": "hook_respond", "value": {...}}` alongside `emit, complete, resolve,
  cancel, subscribe`. `on: {type: "hook.request", ...}` becomes a valid trigger.
- `tests/contracts/hooks.json`: runtime `{"event_capacity": 8}`; a
  `prompt_source` returning one system fragment, a `tool_provider` returning the
  `echo` tool, an `on_tool_call` hook rewriting arguments, an `after_iteration`
  hook; `on` triggers at each `hook.request` occurrence; expected events include
  each `hook.request` in place (after `turn.started`, before
  `iteration.started`; between `message.completed` and `tool.completed`;
  before `turn.completed`), and expected messages show the temporary prompt
  absent from history and the rewritten arguments in the tool result.
- `tests/contracts/approval.json`: `action_register` for a `write` and a `read`
  action; first call auto-allowed (`read`), second produces an approval
  `hook.request`; allow → `tool.completed` success; third denied →
  `tool.completed` `permission_denied` `"denied by user"` written to history and
  the model's next request contains the paired failure (same shape as
  `tests/contracts/tool-error.json`).
- `tests/contracts/hook-cancel.json`: register an `on_tool_call` hook; the
  driver never answers the `hook.request`; `cancel` on its occurrence; expected
  events end with one cancellation-form `tool.completed` and a single
  `turn.cancelled`, no second model request; a late `hook_respond` after the turn
  is asserted `not_found` outside the vector comparison (runtime unit test), since
  vectors assert events/history only.
- `tests/contracts/hook-error.json`: respond
  `{"error":{"code":"invalid_argument","message":"blocked"}}` to
  `before_iteration`; expected `turn.failed` with that error and no
  `message.completed`/`appended` assistant message.
- Normalization (`scripts/parity.mjs`): add `hook_request_id` and `hook_id` to the
  sequential ID map (each kind maps from 1 to an alias in first-seen order); event
  payload normalization keeps `request_id`, `hook_id`, `kind`, and payload fields
  by reference. Raw events are validated with `schema/events.v1.json` first via
  `scripts/lib/schema-lite.mjs`; missing `hook.request` events, duplicate
  terminals, or differing history fail as today.
- Non-response/backpressure determinism: vectors never rely on timing; the
  "never answers" paths are driven by explicit `on` events (e.g. trigger `cancel`
  on the `hook.request` occurrence) or by Rust/Node unit tests with
  `tokio::time::timeout` patterns. Backpressure tests are Rust-only with a tiny
  `event_capacity` because the vector harness always consumes events.
- Cross-language parity command: `node scripts/parity.mjs` (Rust, Node, C++ drivers
  at `scripts/parity.mjs:11`) after the new vectors are added; the three raw
  outputs must match each other and the hand-written expectations, as required by
  `AGENTS.md` §3.3.

## Open questions for maintainer sign-off

1. **Compatibility decision.** Additive within `abi_version = 1` /
   `schema_version = 1` (new exports + one new event type, emitted only when the
   new API is used), or bump `schema_version` for the new event type?
   *Recommended:* keep `abi_version = 1` and `schema_version = 1`; treat the new
   event type as additive per `AGENTS.md` §2.2-§2.3 and record it in the event
   table.
2. **Scope of the first implementation.** Which hook kinds land first?
   *Recommended:* phase 1 = `on_tool_call` (with `approval_policy` +
   `axiom_action_register`) and `prompt_source`; phase 2 = `before_iteration`,
   `after_iteration`, `tool_provider` (the last needs the dynamic host-tool
   internal adapter). Phase 1 already removes the Node/Qt approval duplication.
3. **Event delivery vs. dedicated queue.** Confirm `hook.request` on the session
   event stream rather than a separate `axiom_hook_poll` queue (option D).
   *Recommended:* event stream; it gives `seq` ordering with `tool.completed` and
   `turn.completed` for free and matches `provider.request`.
4. **Unanswered-hook timeout.** Should `RuntimeConfig` grow an optional
   `hook_timeout_ms` (additive, default omitted = no timeout), or is
   cancel/shutdown the only escape?
   *Recommended:* no timeout in v1; document that the host must answer or the
   turn waits until cancelled.
5. **`before_iteration` message rewriting.** Rust hooks receive `&mut ChatRequest`
   and could rewrite `messages`; the bridge delta exposes only `params`, `model`,
   and `tools`. Accept the narrower bridge surface, or add `messages` (with
   full-history revalidation)?
   *Recommended:* keep the bridge narrower (params/model/tools); do not let host
   hooks rewrite the system prompt, committed history, or temporary fragments
   over the ABI.
6. **Pending-table capacity and `hook_queue_full`.** Bound the pending hook table
   by `event_capacity` and report `invalid_state`/`hook_queue_full` to the turn
   (as designed), or allow an explicit `max_pending_hooks` config field?
   *Recommended:* reuse `event_capacity` (no new config); 4096 is ample because at
   most one request per turn is pending.
7. **Custom `SessionStore` over the ABI.** Out of scope for this design (requires
   async `load`/`append`/`delete` and `restore_session` semantics, `host.rs` and
   `runtime.rs:249,475`); design it as a later hook kind (`session_store`) or a
   separate spike?
   *Recommended:* separate follow-up; keep the hook kind enum add-only so
   `session_store` can be added later without an ABI break.
8. **Action metadata scope.** Should `axiom_action_register` also cover Rust tools
   for Tauri/Node (`register_tool_action`, `host.rs:183`), or only host tools
   registered through the ABI?
   *Recommended:* ABI action registration is for host tools only; in-process
   embeddings (Tauri, Rust) keep using `host.rs` directly and are out of scope for
   the command surface.
