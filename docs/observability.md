# AxIom observability

AxIom emits structured tracing metadata with the fixed target `axiom` and a strict field allow-list.
Prompts, generated text, reasoning, tool arguments/results, signatures, credentials, headers, and URLs
are never recorded. The library never installs a global subscriber and never holds an entered span guard
across an `.await`.

## Span hierarchy and OTel mapping

Span fields are the exact fields set by the span builders in
[`crates/axiom-runtime/src/telemetry.rs`](../crates/axiom-runtime/src/telemetry.rs):

| AxIom span | Parent | Span fields | Host OTel mapping |
|---|---|---|---|
| `axiom.session` | none | `session_id`, `parent_session_id`, `parent_invocation_id`, `provider_id`, `model` | Span name `axiom.session`; attributes `axiom.session_id`, `axiom.parent_session_id`, `axiom.parent_invocation_id`, `axiom.provider_id`, `axiom.model` |
| `axiom.turn` | `axiom.session` | `session_id`, `turn_id` | Child span; attributes `axiom.session_id`, `axiom.turn_id` |
| `axiom.iteration` | `axiom.turn` | `session_id`, `turn_id`, `iteration` | Child span; `axiom.iteration` is 1-based |
| `axiom.provider` | `axiom.iteration` | `session_id`, `turn_id`, `iteration`, `provider_id`, `model`, `attempt` | Child span for each request attempt; `axiom.attempt` is 1-based and retries reuse the iteration with a new provider span |
| `axiom.tool` | `axiom.iteration` | `session_id`, `turn_id`, `iteration`, `invocation_id`, `tool_name` | Child span around tool execution/await; subagent child sessions carry `parent_session_id` and `parent_invocation_id` on `axiom.session` |

Span builders do not set status or error-code attributes. Lifecycle status and error codes are carried
by structured `LogRecord`s and, when enabled, `diagnostic` events.

## Allow-list and lifecycle records

`ALLOWED_FIELDS` in [`crates/axiom-core/src/telemetry.rs`](../crates/axiom-core/src/telemetry.rs) is:

`session_id`, `parent_session_id`, `child_session_id`, `turn_id`, `invocation_id`, `request_id`,
`parent_invocation_id`, `iteration`, `provider_id`, `model`, `tool_name`, `attempt`, `delay_ms`,
`duration_ms`, `input_tokens`, `output_tokens`, `dropped_messages`, `budget_tokens`, `status`,
`error_code`, `level`, `target`, `message`.

`LogRecord` has top-level `level`, `target`, and `message` fields plus a `fields` map. The runtime filters
every entry placed in `fields` through `is_allowed_field`; top-level record fields are structured
fields of the record, not entries that are automatically copied into `fields`.

Lifecycle records flow to `tracing` with target `axiom` and to the optional host sink. Typical records
carry metadata only: session lifecycle (`session_id`, `provider_id`, `model`), turn status (`status`,
`input_tokens`, `output_tokens`, `error_code`), provider request/retry/failure (`iteration`, `attempt`,
`delay_ms`, `error_code`), context-budget trimming (`iteration`, `input_tokens`, `dropped_messages`,
`budget_tokens`), and tool invocation/completion (`invocation_id`, `tool_name`, `status`). When at
least one committed turn is dropped, one `info` record is emitted with target `axiom.context_budget`
and message `history trimmed`.
Record messages are fixed lifecycle descriptions, never model or tool content.

## Host integration

```rust
use std::sync::Arc;
use axiom_runtime::{LogRecord, Runtime};

fn install_sink(runtime: &Runtime, sink: Arc<dyn Fn(&LogRecord) + Send + Sync>) {
    runtime.set_log_sink(Some(sink));
}
```

Pass `None` to unregister. The sink is invoked without internal runtime locks on arbitrary runtime
threads, and host panics are isolated by the runtime. The sink must not block or reenter the runtime;
clone what you need and return quickly. Once `set_log_sink` returns, no new invocation of the previous
sink starts, and disabling the sink stops further delivery.

To bridge into an OTel SDK, install a normal `tracing` subscriber in the host (the library never does),
forward `axiom` spans as listed above, and map lifecycle records to OTel log records/events using the
same attribute names. Do not copy unallowlisted fields even if a host subscriber observes more.

C ABI hosts use `axiom_set_log_callback(runtime, cb)`; the callback receives levels
trace/debug/info/warn/error = 0/1/2/3/4 and borrowed `target`, `message`, and `fields_json` strings valid
only during the callback. Pass `NULL` to unregister. The callback may run on any background thread and
must not hold internal locks, block, reenter, or unwind across the boundary. See
[`crates/axiom-capi/ABI.md`](../crates/axiom-capi/ABI.md) and
[`crates/axiom-capi/src/logging.rs`](../crates/axiom-capi/src/logging.rs) for the full contract and
unload ordering.

## Diagnostics events

`RuntimeConfig.diagnostics` defaults to `false`. When `diagnostics = true`, non-fatal session-owned
warnings are also appended to that session's event stream as `diagnostic` events with
`{level, target, message, fields}` where `fields` contains only allow-listed metadata. The current
warning emission is provider retry, with `level = warn`, `target = "axiom.provider"`, and fields
`attempt`, `delay_ms`, `error_code`, and `provider_id`. A trimmed iteration also emits one `info`
diagnostic with `target = "axiom.context_budget"`, message `history trimmed`, and fields
`session_id`, `turn_id`, `iteration`, `input_tokens`, `dropped_messages`, and `budget_tokens`.
`diagnostic` events are never logged recursively.
Enabling diagnostics does not change the payloads of non-diagnostic events; it adds `diagnostic` events
(which occupy sequence numbers).

A unique sentinel placed in prompts, tool arguments/results, error messages, or headers must never
appear in `LogRecord`s or `diagnostic` fields; `crates/axiom-runtime/tests/telemetry.rs` asserts this
along with span hierarchy, allow-list filtering, sink toggling, and default-off diagnostics.

## Reference sources

- [`crates/axiom-core/src/telemetry.rs`](../crates/axiom-core/src/telemetry.rs)
- [`crates/axiom-runtime/src/telemetry.rs`](../crates/axiom-runtime/src/telemetry.rs)
- [`crates/axiom-runtime/tests/telemetry.rs`](../crates/axiom-runtime/tests/telemetry.rs)
- [`crates/axiom-capi/src/logging.rs`](../crates/axiom-capi/src/logging.rs)
- [`crates/axiom-capi/ABI.md`](../crates/axiom-capi/ABI.md)
