# AxIom observability

AxIom emits structured tracing metadata with the fixed target `axiom` and a strict field allow-list.
Prompts, generated text, reasoning, tool arguments/results, signatures, credentials, headers, and URLs
are never recorded. The library never installs a global subscriber and never holds an entered span guard
across an `.await`.

## Span hierarchy and OTel mapping

| AxIom span | Parent | Allowed metadata fields | Host OTel mapping |
|---|---|---|---|
| `axiom.session` | none | `session_id`, `parent_session_id`, `parent_invocation_id`, `provider_id`, `model` | Span name `axiom.session`, attributes `axiom.session_id`, `axiom.parent_session_id`, `axiom.provider_id`, `axiom.model` |
| `axiom.turn` | `axiom.session` | `session_id`, `turn_id` | Child span; `axiom.turn_id`; close on `turn.completed`/`turn.failed`/`turn.cancelled` with status + `error_code` |
| `axiom.iteration` | `axiom.turn` | `session_id`, `turn_id`, `iteration` | Child span; `axiom.iteration` (1-based) |
| `axiom.provider` | `axiom.iteration` | `provider_id`, `model`, `attempt`, `status`, `error_code` | Child span for each request attempt; `axiom.attempt` (1-based; retries reuse iteration and get a new provider span) |
| `axiom.tool` | `axiom.iteration` | `session_id`, `turn_id`, `invocation_id`, `tool_name`, `status`, `error_code` | Child span around tool execution/await; `axiom.invocation_id`; subagent child sessions carry `parent_invocation_id` on `axiom.session` |

Lifecycle records (`LogRecord = {level, target, message, fields}`) use only whitelisted keys:
`session_id`, `parent_session_id`, `parent_invocation_id`, `turn_id`, `iteration`, `provider_id`,
`model`, `attempt`, `delay_ms`, `duration_ms`, `invocation_id`, `tool_name`, `usage`, `status`,
`error_code`.

## Host integration

```rust
use std::sync::Arc;
use axiom_runtime::{LogRecord, Runtime};

fn install_sink(runtime: &Runtime, otel: Arc<impl Fn(&LogRecord) + Send + Sync + 'static>) {
    runtime.set_log_sink(Some(otel));
}
```

The sink is invoked without internal runtime locks on arbitrary runtime threads. It must not block or
reenter the runtime; clone what you need and return quickly. Pass `None` to unregister; once the call
returns, no old sink pointer is used again.

To bridge into an OTel SDK, install a normal `tracing` subscriber in the host (the library never does),
forward `axiom` spans as listed above, and map lifecycle records to OTel log records/events with the same
attribute names. Do not copy unallowlisted fields even if a host subscriber observes more.

## Diagnostics events

With `RuntimeConfig.diagnostics = true`, non-fatal session-owned warnings are also appended to that
session's event stream as `diagnostic` events `{level, target, message, fields}` where `fields` contains
only allow-listed metadata. Example: a `provider.retry` attempt also emits a `warn` diagnostic with
`attempt`, `delay_ms`, `error_code`, `provider_id`, and `model`. `diagnostic` events are never logged
recursively. A unique sentinel string placed in prompts, tool arguments/results, or headers must never
appear in `LogRecord`s or `diagnostic` fields.
