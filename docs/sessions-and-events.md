# Sessions, turns, and events

## Configuration and validation

`SessionConfig = { profile, initial_messages? }` is validated before a session is created. The full
field definitions and constraints are in [`schema/config.v2.json`](../schema/config.v2.json); the frozen
v1 schema files (`schema/config.v1.json`, `schema/events.v1.json`) remain packaged for reference.

`AgentProfile` fields and defaults:

| Field | Default | Notes |
|---|---|---|
| `provider_id` | required | Must name a registered provider or bridge |
| `model` | required | Non-empty |
| `system_prompt` | `""` | Sent with requests when non-empty; not persisted in committed history |
| `params` | `{}` | `GenerationParams`; validated for non-finite values and positive `max_tokens` |
| `tools` | omitted | Omitted means all registered tools; `[]` disables tools; names must be unique and non-empty |
| `max_iterations` | `16` | Positive integer |
| `tool_concurrency` | `1` | Positive integer; configured tool concurrency window |
| `turn_policy` | `"reject"` | `"reject"` or `"fifo"` for turns submitted while another turn is active |
| `context_budget` | omitted | Optional `{ max_input_tokens }` positive integer input-token budget; omitted disables trimming |

`TurnInput = { text, images? }` rejects blank (whitespace-only) text with `invalid_argument`; blank
text is allowed only when `images` is non-empty. Each `images` entry is an image content part
`{"type":"image","source":{"kind":"base64","media_type":"image/png|image/jpeg|image/webp|image/gif","data":"…"},"detail"?: "low"|"high"|"auto"}`.
The runtime stages the user message as a text part (when non-empty) followed by the image parts in
order; text-only input remains `{"text":"…"}` and produces the same message as v1.

Image limits are compile-time constants (decoded bytes, not configurable):

| Constant | Value | Scope |
|---|---|---|
| `MAX_IMAGE_BYTES` | 5 MiB | one image part |
| `MAX_IMAGES_PER_MESSAGE` | 8 | image parts in one message and in one `TurnInput.images` |
| `MAX_MESSAGE_IMAGE_BYTES` | 20 MiB | image bytes in one message |
| `MAX_TURN_IMAGE_BYTES` | 20 MiB | image bytes in one `TurnInput` |
| `MAX_HISTORY_IMAGE_BYTES` | 64 MiB | image bytes across imported/restored history |

Base64 must be standard RFC 4648 padded base64 with no whitespace or data URI prefix; validation
scans the alphabet/padding and derives the decoded length arithmetically without allocating a decoded
buffer. Image parts are valid only in `user` messages and `TurnInput.images`: `system`, `assistant`,
and `tool` messages reject images (`tool` messages stay exactly one serialized `ToolOutput` text part).
`source.kind` values other than `"base64"` (including future URL kinds) and unknown fields are rejected
with `invalid_argument`, and the runtime never fetches URLs or dereferences paths.

`initial_messages` imports a complete history and must satisfy `validate_history`: optional leading
`system` messages; a `user` message starts a turn and must be followed by an `assistant` message; an
assistant message with tool calls must be followed immediately by exactly one `tool` message per call
id; missing, duplicate, or unpaired tool results and invalid role ordering are rejected. User messages
must contain text or an image; image parts in `system`/`assistant`/`tool` messages and histories over
`MAX_HISTORY_IMAGE_BYTES` are rejected, and restore/import validate identically. Empty history is
valid. Entry-level validation failures report `invalid_argument` and do not start a task.
`create_session` also requires the profile provider to exist, returning `not_found` otherwise.

## Turn execution

Each session runs one turn at a time through a serial driver:

`turn.started` -> `iteration.started` -> (`provider.retry` or streaming deltas)* -> `message.completed`
-> optional tool phase -> next `iteration.started` or a single terminal event.

- The user input is staged once per turn (text part if non-empty, then image parts in order).
  Temporary prompt fragments from extensions are not persisted and remain text-only.
- Turn input text is limited to 4 MiB (4,194,304 bytes), the session-level context to 1 MiB
  (1,048,576 bytes), and images by the `MAX_*` limits above; inputs exceeding a limit are rejected at
  entry with `invalid_argument`. Export and history keep inline base64 verbatim; the runtime never
  strips or downsamples image parts.
- Each request is built from the session system prompt, extension fragments, committed history, and
  staged messages for the current turn. When `AgentProfile.context_budget` is set, each request omits
  the oldest complete committed turns so that the estimated input size (`messages` plus `tools`,
  bytes/3 heuristic; image parts count their media type and base64 data length) does not exceed
  `max_input_tokens`; protected content (system prompt, session
  context, prompt-source fragments, current turn input and all staged messages, tools) and
  tool-call/result groups are kept or dropped whole and never split; committed history, the store,
  and `export_messages` are unchanged. A request whose protected content exceeds the budget fails
  the turn with `invalid_argument` (`context_budget_exceeded`) without sending it. Trimming runs
  before `before_iteration` hooks and once per iteration; retries reuse the same request.
- Retryable provider failures emit `provider.retry` and perform a cancellable sleep without adding an
  iteration. Exhausted retries, failure after a host-visible delta event was emitted, or a stream
  without a finish result in `turn.failed`.
- `message.completed` carries the assembled assistant message. Empty arguments in tool-call deltas are
  treated as `{}`; invalid or duplicate call IDs or non-object arguments fail the turn with
  `provider_error` without executing partial calls.
- Tool calls are validated, executed within the profile tool filter and concurrency window, and
  serialized back into tool messages at the original call index. Without tool calls the turn completes
  with `reason = "complete"`; on the final allowed iteration with tool calls it completes with
  `reason = "max_iterations"` without another model request.
- Per-iteration usage takes the last cumulative snapshot reported by the provider (0 when unreported).
  `turn.completed.usage` is the sum across iterations.
- On success, the complete staged user/assistant/tool sequence is appended atomically through
  `SessionStore::append`, and history is updated before `turn.completed` is emitted. On failure or
  cancellation, the staged turn is discarded so partial tool history is not stored.

Hand-written contract vectors in [`tests/contracts/`](../tests/contracts/) (`text.json`, `tool.json`,
`tool-error.json`, `cancel.json`, `subagent.json`, `image.json`) show the exact event ordering,
payloads, and history for each scenario.

**Session context.** `Session::set_context(Option<String>)` installs a temporary system message that is
injected into every request after the profile system prompt. It is effective for turns that start
after the call (a running turn keeps the context it was built with) and is never persisted to committed
history or `initial_messages` imports, so it does not appear in `export_messages`. Passing `None` or
whitespace-only text clears it; no event is emitted for set or clear. Binding names: `set_context`
(Rust `Session`, also `clear_context` in C++), `setContext` (Node `Session`/`ControlledSession` and
Qt `AxiomClient`), `axiom_set_context` (Tauri command), and `axiom_session_set_context` (C ABI; see
[`crates/axiom-capi/ABI.md`](../crates/axiom-capi/ABI.md)).

## Event contract

The event envelope is `{ schema_version: 2, seq, session_id, turn_id: u64 | null, ts_ms, type, data }`.
`seq` starts at 1 per session and increments contiguously; ordering is defined by `seq`, and `ts_ms` is
informational only. IDs and `seq` are limited to `1..=9007199254740991`. Fields are `snake_case`, the
enum tag is `type`, absent optional fields are omitted except envelope `turn_id`, which is `null` when
there is no turn. The JSON Schema for a single event and `EventBatch` lives in
[`schema/events.v2.json`](../schema/events.v2.json).

Hosts that prefer a resolved outcome over watching for terminal events can use the controlled-session
wrappers (Rust `ControlledSession::run`, Node `session.run(input)`, Tauri `axiom_run`), which resolve
with the turn outcome while an internal pump keeps the same event contract; see
[embedding.md](embedding.md#controlled-sessions-approvals-and-outcome-style-runs).

| `type` | `data` |
|---|---|
| `session.created` | `session_id`, optional `parent_session_id`, `profile` |
| `turn.started` | `turn_id` |
| `iteration.started` | `turn_id`, `iteration` (1-based) |
| `text.delta` | `delta` |
| `reasoning.delta` | `delta` (display-only; not persisted to normal history) |
| `message.completed` | `message` (full assistant message) |
| `tool.invocation_requested` | `invocation_id`, `tool_call_id`, `tool_name`, `arguments` (host tools only) |
| `tool.progress` | `invocation_id`, `tool_call_id`, `delta` (optional; emitted by host tools via `tool_progress` and Rust tools via `ctx.progress.emit`; `delta` is non-empty and at most `MAX_TOOL_PROGRESS_DELTA_BYTES` = 16 KiB; a full queue returns `invalid_state` `tool_progress_queue_full` — yield and resend the same delta; accepted only while the invocation is active, and a host invocation rejects progress once `complete_tool` has accepted its result; always precedes that invocation's `tool.completed` and any turn terminal event) |
| `tool.completed` | `invocation_id`, `tool_call_id`, plus flattened `ToolOutput` (`is_error` with `result` or `error`) |
| `provider.request` | `request_id`, `provider_id`, `request` (`ChatRequest`; bridge providers only) |
| `provider.retry` | `attempt` (1-based), `delay_ms`, `error` (`ProviderError`) |
| `turn.completed` | `reason` (`complete` \| `max_iterations`), `final_message`, `usage` (`input_tokens`, `output_tokens`) |
| `turn.failed` | `error` (`AxiomError`) |
| `turn.cancelled` | `turn_id` |
| `subagent.started` | `parent_session_id`, `child_session_id`, `invocation_id`, `status: "running"` |
| `subagent.finished` | `parent_session_id`, `child_session_id`, `invocation_id`, `status: "completed" \| "failed" \| "cancelled"` |
| `diagnostic` | `level`, `target`, `message`, `fields` (only when `RuntimeConfig.diagnostics = true`) |

Events carry no image parts: `message.completed` and `turn.completed.final_message` are assistant
messages (text-only), and user messages are never emitted as events. `provider.request` embeds the full
bridge `ChatRequest`, so a bridge host receives image parts inside that event and must map or reject
them; built-in providers emit no event containing image bytes. Image data never enters errors, logs,
diagnostics, or `Debug` output (base64 payloads are redacted).

Subagent child sessions have their own event stream and `seq` sequence starting at 1. The parent stream
reports only child start/finish and its own tool lifecycle. Tolerate additive fields within schema v2.

## Subscription and backpressure

The event capacity (`RuntimeConfig.event_capacity`, default 4096) is the maximum retained events per
session, including events already read but still replayable. The queue is bounded and lossless: when
full, production pauses instead of dropping or overwriting unread events. Unsubscribed sessions are
backpressured the same way.

`Session::subscribe(after_seq)` installs the single consumer:

- `after_seq = 0` starts from the first retained event.
- With retained events, the accepted resubscription range is `[oldest retained seq - 1, delivered
  high-water mark]`; an empty bus accepts `[0, 0]`.
- A cursor older than the retained range returns `invalid_state` (the oldest events were evicted only
  after the previous consumer cursor acknowledged them).
- A cursor past the high-water mark that would skip unread events returns `invalid_argument`.
- A second concurrent consumer returns `invalid_state`.

`EventStream::next_batch()` awaits 1 to 64 events without waiting to fill a batch; `poll(timeout)`
blocks up to the timeout, with `timeout = 0` non-blocking and timeout returning `Ok(None)`. The cursor
advances only after successful delivery, so a timeout does not consume events. Dropping or closing the
stream releases consumer rights but keeps unread events in the bus; resubscription uses the cursor
bounds above. Deletion or runtime shutdown closes the bus and wakes waiters with `invalid_state`.
`Session::subscribe` on a deleted session returns `invalid_state`; looking up a missing or deleted
session through `Runtime::session` returns `not_found`.

| Situation | Error code |
|---|---|
| Cursor too old for retained range | `invalid_state` |
| Cursor would skip unread events | `invalid_argument` |
| Second consumer while active | `invalid_state` |
| Bus closed by delete/shutdown | `invalid_state` |
| Session has an active or queued turn (delete/conflict) | `session_busy` (or `session_busy` submit conflict under `reject`) |
| Unknown session, tool, turn, invocation, or bridge request | `not_found` |

## Cancellation and queued turns

`Session::cancel(turn_id)` requests cooperative cancellation:

- Active turn: cancels the turn token, interrupting provider requests, retry sleeps, tools, bridges, and
  subagent waits. If the turn has already entered commit, cancellation returns `invalid_state`
  ("turn commit has already started").
- Cleanup emits a cancellation-form `tool.completed` (`is_error: true`, `error.code: "cancelled"`) for
  each unfinished invocation in invocation-id order, paired `subagent.finished` events where a child
  was started, and finally exactly one `turn.cancelled`.
- FIFO queued turn: marks the queued entry cancelled; when it reaches the front of the queue it emits
  exactly one `turn.cancelled` and does not start a provider request.
- An unmatched turn ID returns `not_found`. A session under `turn_policy = "reject"` returns
  `session_busy` for a new submission while a turn is active or queued; `"fifo"` enqueues it.

Per-invocation cancellation (`Session::cancel_invocation(invocation_id)` /
`Runtime::cancel_invocation(session_id, invocation_id)`) cancels one active invocation without
cancelling its turn: it produces exactly one cancellation-form `tool.completed` (`is_error: true`,
`error.code: "cancelled"`) for that invocation and the turn continues so the model sees the cancelled
result. Unknown, completed, or other-session invocations return `not_found`; a host invocation whose
result was already submitted returns `invalid_state`. A host completion that arrives after the
cancellation returns `not_found`.

Late, duplicate, or wrong-ID tool backfills (`complete_tool`) and bridge completes return `not_found`
without emitting events or mutating history. Host side effects that already occurred cannot be rolled
back.

## Persistence and session lifecycle

`MemorySessionStore` is the default store; it isolates committed history by session ID and supports
`load`, `append`, and `delete`.

`Runtime::with_store(config, store)` accepts any `SessionStore`:

- Creating a session performs no store I/O; `initial_messages` is written with the first successful
  `append`, once. Restored sessions are not rewritten.
- All history-ingestion paths (`SessionConfig.initial_messages`, `Runtime::import_session`, and
  `restore_session` after `store.load`) enforce `MAX_HISTORY_BYTES` (32 MiB estimated serialized
  JSON size, counting text, image media type/base64 data/detail, tool-call arguments, and
  `anthropic_blocks`); an oversized history is rejected with `invalid_argument` before any session
  becomes visible. Growth of a live session's history over many turns and `export_messages()` are
  not bounded by this limit.
- `restore_session(id, profile)` validates the ID, profile, and provider, reserves the ID against
  duplicate restore, calls `store.load(id)`, validates the loaded history (shape, image limits, and
  `MAX_HISTORY_BYTES`), registers the session with
  its preserved ID, advances the runtime session-ID high-water mark, and emits `session.created` on its
  fresh event bus. Failure releases the reservation and never exposes a partial session. Empty history
  is valid.
- Synchronous `delete_session(id)` applies only to the default memory store; with a custom store it
  returns `invalid_state` pointing to `delete_session_async`.
- `delete_session_async(id)` runs `store.delete` on the runtime's internal pool while holding exclusive
  ownership of an idle session, removes the session after storage succeeds, closes its event bus, and
  restores availability (`deleting = false`) if storage fails.
- Deleting an idle session requires no active or queued turn (`session_busy` otherwise) and rejects an
  already deleted session with `not_found`. A deleted session cannot submit (`invalid_state`), cannot
  subscribe (`invalid_state`), and is absent from `list_sessions` and `Runtime::session` (`not_found`).

`Session::export_messages()` returns a snapshot of committed history, including imported
`initial_messages`. `Runtime::list_sessions()` returns ascending IDs.

`Runtime::import_session(id, profile, history)` restores a session on the default memory store from an
inline history instead of a store callback (this is what the C ABI, Node, and Tauri bindings use):

- Validates the ID, profile, provider, and history (`invalid_argument` for a bad ordering, such as an
  assistant message with no preceding user message, or a history exceeding `MAX_HISTORY_BYTES`);
  rejects an existing or concurrently restoring ID with `invalid_state`; an unknown provider is
  `not_found`.
- Writes the history into the in-memory store before emitting `session.created` as the first event,
  preserves the ID, advances the session-ID high-water mark so the ID is never reused, and does not
  re-append the imported history on the next turn.
- A runtime built with `Runtime::with_store` rejects `import_session` with `invalid_state`; custom stores
  use `restore_session` plus `store.load`.

`Session::profile()` returns a snapshot of the session's profile. Bindings expose the profile alongside
each session through `axiom_session_list_info`, `listSessionInfos`, and `AgentState::list_for`, as sorted
`{session_id, profile}` entries.

`shutdown()` is idempotent: it stops accepting new work (`invalid_state`), cancels active and queued
turns, closes session buses, wakes stream and backpressure waiters, and reaps the manager thread.
Explicit teardown does not guarantee terminal event delivery when no consumer exists; hosts should
cancel and drain before shutting down.

## Reference sources

- [`crates/axiom-core/src/config.rs`](../crates/axiom-core/src/config.rs)
- [`crates/axiom-core/src/event.rs`](../crates/axiom-core/src/event.rs)
- [`crates/axiom-core/src/error.rs`](../crates/axiom-core/src/error.rs)
- [`crates/axiom-core/src/model.rs`](../crates/axiom-core/src/model.rs)
- [`crates/axiom-runtime/src/runtime.rs`](../crates/axiom-runtime/src/runtime.rs)
- [`crates/axiom-runtime/src/session.rs`](../crates/axiom-runtime/src/session.rs)
- [`crates/axiom-runtime/src/turn.rs`](../crates/axiom-runtime/src/turn.rs)
- [`crates/axiom-runtime/src/event_bus.rs`](../crates/axiom-runtime/src/event_bus.rs)
- [`crates/axiom-runtime/src/store.rs`](../crates/axiom-runtime/src/store.rs)
- [`tests/contracts/`](../tests/contracts/)
