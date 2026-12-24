# Providers

## Configuration

Built-in providers are configured through `ProviderConfig`:

| Field | Required | Notes |
|---|---|---|
| `id` | yes | Unique provider ID; non-empty and no surrounding whitespace |
| `kind` | yes | `"openai-compatible"` or `"anthropic"` |
| `api_key` | yes | Non-empty; backend-only |
| `base_url` | no | Must use `https://`, or `http://` only for loopback authorities; trailing slashes trimmed before appending paths |
| `headers` | no | String map; valid header names/values, no case-insensitive duplicates |
| `preserve_thinking` | no | Anthropic only; `true` on another kind is `invalid_argument` |

Validation happens at entry (`RuntimeConfig::validate` and `validate_provider_config`) before any
runtime state or request starts. Duplicate provider IDs, empty IDs, invalid URLs, invalid headers,
protected header overrides, and `preserve_thinking` on a non-Anthropic provider are rejected with
`invalid_argument`. Protected headers that custom headers may not override (case-insensitive):
`authorization`, `x-api-key`, `content-type`, `anthropic-version`, `host`.

Default base URLs are `https://api.openai.com/v1` and `https://api.anthropic.com/v1`. `api_key` and
custom headers are backend-only: `ProviderConfig`'s `Debug` redacts them, and they never enter
profiles, events, errors, or logs. Provider errors omit response bodies, URL query strings, and
headers.

Minimal configuration, consistent with [`schema/config.v1.json`](../schema/config.v1.json):

```json
{
  "providers": [
    {
      "id": "openai",
      "kind": "openai-compatible",
      "api_key": "sk-constructed-example",
      "base_url": "https://gateway.example.com/v1",
      "headers": { "x-tenant": "docs" }
    },
    {
      "id": "anthropic",
      "kind": "anthropic",
      "api_key": "sk-ant-constructed-example",
      "preserve_thinking": true
    }
  ]
}
```

Custom providers use the Rust `Provider` trait (`register_provider`) or a host-driven bridge
(`register_provider_bridge`).

## OpenAI-compatible

Implementation: [`crates/axiom-providers/src/openai.rs`](../crates/axiom-providers/src/openai.rs).

- Endpoint: `POST {base_url}/chat/completions` with `Authorization: Bearer <api_key>` and JSON body.
- Request body sends `model`, messages, optional `tools` (`type: "function"` with `function.name`,
  `description`, `parameters`), `stream: true`, `stream_options.include_usage: true`, optional
  `temperature`/`max_tokens`, and `params.extra`. `params.extra` may not override reserved keys
  `model`, `messages`, `tools`, `stream`, `stream_options`, `temperature`, or `max_tokens`.
- Messages map roles directly; assistant tool calls serialize as `tool_calls` with JSON-string
  `arguments`; tool messages use `role: "tool"`, `tool_call_id`, and `content`.
- SSE decoding reads a single choice: `choices[0].delta.content` becomes `text_delta`,
  `delta.reasoning_content` becomes `reasoning_delta`, and `delta.tool_calls` entries are forwarded as
  `tool_call_delta` with `index`, optional `id`/`name`, and `arguments_delta` for the runtime to
  assemble.
- Usage maps `prompt_tokens`/`completion_tokens` to `input_tokens`/`output_tokens`. `finish_reason` maps
  `stop` -> `stop`, `tool_calls` -> `tool_calls`, `length` -> `length`, other -> `other`.
- The single `usage` (defaulting to zero when unreported) is emitted first, then `finish`, only after
  `[DONE]` is read. Stream `error` events, `error` payloads, malformed JSON, malformed known fields,
  truncated streams, and streams ending before `[DONE]` return `provider_error`.

## Anthropic

Implementation: [`crates/axiom-providers/src/anthropic.rs`](../crates/axiom-providers/src/anthropic.rs).

- Endpoint: `POST {base_url}/messages` with `x-api-key` and `anthropic-version: 2023-06-01`.
- `max_tokens` defaults to `4096` when the generation params omit it. System messages are lifted to a
  top-level `system` string; tools use `input_schema`; assistant tool calls become `tool_use` blocks;
  tool messages become `tool_result` blocks under a user message (adjacent blocks with the same role
  merge) and preserve `is_error` derived from the serialized `ToolOutput`. `params.extra` may not
  override `model`, `messages`, `system`, `tools`, `stream`, `max_tokens`, or `temperature`.
- SSE parsing handles `message_start`, `content_block_start` and `content_block_delta` and
  `content_block_stop` (text, thinking, signature, `input_json_delta.partial_json`, and
  `redacted_thinking`), `message_delta` (cumulative usage and `stop_reason`), `message_stop`, and
  ignores `ping` and unknown non-error events. Error events, malformed known events, unclosed blocks,
  `message_stop` without start or stop reason, and truncated streams return `provider_error`.
- Text and thinking deltas become `text_delta` / `reasoning_delta`; `tool_use` blocks emit a
  `tool_call_delta` with ID/name and subsequent `arguments_delta` pieces. `stop_reason` maps
  `end_turn` -> `stop`, `tool_use` -> `tool_calls`, `max_tokens` -> `length`, other -> `other`.
- On `message_stop`, usage is emitted before the single `finish`.
- `preserve_thinking = true` captures the native content blocks (text, thinking with signature,
  tool_use, redacted_thinking) in block index order as the internal `StreamChunk::AnthropicBlocks`
  variant. The runtime stores them in the assistant message's `anthropic_blocks` only when explicitly
  preserved, and the Anthropic client re-sends those blocks unchanged on the next request. By default
  reasoning is not stored, and a request whose `params.extra` contains `thinking` fails with
  `provider_error` unless `preserve_thinking = true`. `AnthropicBlocks` is internal and cannot be
  emitted over a bridge.

## Retry and failure policy

`RetryConfig` defaults live in core: `max_retries = 3`, `base_delay_ms = 250`, `max_delay_ms = 8000`.
`max_retries = 0` disables retries. Only the runtime executes retries; provider clients never stack
their own retries.

- Retryable failures: HTTP `429`, HTTP `5xx`, and network failures (`ProviderError::is_retryable`).
  Other HTTP statuses and protocol errors are not retried.
- HTTP timeouts: connections time out after 30 seconds of connection establishment, and a stream that
  produces no bytes for 5 minutes fails with a retryable network error (`stream idle timeout`).
  There is no total-request timeout, so healthy long generations are never aborted by elapsed time.
- Backoff for retry number `retry_no` (1-based):
  `floor(min(max_delay_ms, base_delay_ms * 2^(retry_no - 1)) * jitter)` with saturating arithmetic and
  uniform `jitter` in `[0, 1)`. If the response carries a valid numeric `Retry-After` header (seconds),
  the delay is raised to at least that value in milliseconds.
- Before each retry the runtime emits `provider.retry {attempt, delay_ms, error}` and performs a
  cancellable sleep. Retries do not increase the iteration count.
- A stream may only be reopened before the first host-visible delta event is emitted. Chunks that
  produce no event (usage, tool-call deltas, finish) stay internal to the assembler and do not block
  reopening; once a delta event has been emitted, failure results in `turn.failed` with no replay.
- `ProviderError` serializes with fixed `code: "provider_error"` plus optional `status`, `network`, and
  `retry_after_ms`. Error messages are constructed from status/network classification only; response
  bodies, query strings, and headers are never included.
- Cancellation races request send, stream reads, and backoff sleeps; the stream is dropped and no
  further request is issued.

## Provider bridges

A host-driven provider is registered with `Runtime::register_provider_bridge(BridgeConfig { id })` (or
the binding equivalent). Duplicate or empty IDs fail with `invalid_argument`.

Each provider attempt:

1. Allocates a new `RequestId`, registers a bounded data channel (capacity `event_capacity`, minimum
   1) and an independent completion signal, then emits `provider.request {request_id, provider_id,
   request}`.
2. Accepts `StreamChunk` values through `provider_emit(request_id, chunk)`:
   - queue full: `invalid_state` with message `provider_queue_full`; the host yields asynchronously and
     resends the same chunk, never dropping or busy-waiting;
   - unknown/revoked request: `not_found`;
   - chunk after `finish`: `invalid_state` ("provider stream already finished");
   - `AnthropicBlocks`: `invalid_argument` (internal only).
3. Settles through `provider_complete(request_id, None | Some(ProviderError))`. Completion is
   independent of data capacity: chunks already accepted by the bounded channel are drained first.
4. `finish` is staged and delivered to the runtime only after successful completion. Completing a
   request without a queued `finish` fails with `provider_error` ("bridge stream completed without a
   finish chunk"). Error completion is classified by the retry policy; retries allocate a new
   `RequestId`.

Completion removes the request ID; late or duplicate `provider_emit` and `provider_complete` calls
return `not_found`. Turn cancellation or termination revokes all bridge requests for that turn, and the
host must stop the corresponding producer on terminal state. Hosts must not synchronously wait for a
long-running producer inside the task that pumps the session stream.

## Reference sources

- [`crates/axiom-core/src/config.rs`](../crates/axiom-core/src/config.rs)
- [`crates/axiom-providers/src/openai.rs`](../crates/axiom-providers/src/openai.rs)
- [`crates/axiom-providers/src/anthropic.rs`](../crates/axiom-providers/src/anthropic.rs)
- [`crates/axiom-providers/src/sse.rs`](../crates/axiom-providers/src/sse.rs)
- [`crates/axiom-providers/src/retry.rs`](../crates/axiom-providers/src/retry.rs)
- [`crates/axiom-providers/src/http.rs`](../crates/axiom-providers/src/http.rs)
- [`crates/axiom-runtime/src/bridge.rs`](../crates/axiom-runtime/src/bridge.rs)
- [`crates/axiom-runtime/tests/bridge.rs`](../crates/axiom-runtime/tests/bridge.rs)
- [`tests/contracts/tool.json`](../tests/contracts/tool.json)
