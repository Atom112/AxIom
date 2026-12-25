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

Minimal configuration, consistent with [`schema/config.v2.json`](../schema/config.v2.json) (the v1
schema files remain frozen for reference):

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

Built-in providers are only `openai-compatible` and `anthropic`; providers beyond the two built-ins
are out of scope for this release. Custom providers use the Rust `Provider` trait (`register_provider`)
or a host-driven bridge (`register_provider_bridge`); custom protocols use the host provider bridge
recipe below or the Rust `Provider` trait.

## OpenAI-compatible

Implementation: [`crates/axiom-providers/src/openai.rs`](../crates/axiom-providers/src/openai.rs).

- Endpoint: `POST {base_url}/chat/completions` with `Authorization: Bearer <api_key>` and JSON body.
- Request body sends `model`, messages, optional `tools` (`type: "function"` with `function.name`,
  `description`, `parameters`), `stream: true`, `stream_options.include_usage: true`, optional
  `temperature`/`max_tokens`, and `params.extra`. `params.extra` may not override reserved keys
  `model`, `messages`, `tools`, `stream`, `stream_options`, `temperature`, or `max_tokens`.
- Messages map roles directly; assistant tool calls serialize as `tool_calls` with JSON-string
  `arguments`; tool messages use `role: "tool"`, `tool_call_id`, and `content`.
- User messages containing only text stay a plain string `content` (byte-identical to v1). A user
  message with at least one image part becomes an ordered content array: text parts map to
  `{"type":"text","text":…}` and image parts map to
  `{"type":"image_url","image_url":{"url":"data:<media_type>;base64,<data>","detail"?:…}}` with no
  re-encoding; `detail` is included only when the part carried it. System, assistant, and tool messages
  are unchanged (they cannot contain images). An upstream rejection of an image request surfaces as
  `provider_error`; the provider never retries as text or drops parts.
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
- User messages with image parts map content blocks in part order: text parts become
  `{"type":"text","text":…}` and image parts become
  `{"type":"image","source":{"type":"base64","media_type":…,"data":…}}`. A text-only user message keeps
  the single text block shape. `detail` has no Anthropic equivalent and is not sent (it is only a
  rendering hint). Adjacent same-role blocks still merge via the user-message builder, and assistant
  `anthropic_blocks` send-back (`preserve_thinking = true`) is unchanged. An upstream rejection of an
  image request surfaces as `provider_error`; the provider never retries as text or drops parts.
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
  bodies, query strings, headers, and image base64 data are never included.
- Cancellation races request send, stream reads, and backoff sleeps; the stream is dropped and no
  further request is issued.

### Live smoke tests (manual, pre-release)

`crates/axiom-providers/tests/smoke_live.rs` contains opt-in smoke tests that perform one minimal
streaming round trip against each real endpoint. They self-skip unless the key environment variable
is set, so `cargo test` and CI never touch the network:

- `AXIOM_SMOKE_OPENAI_KEY` — enables `openai_compatible_live_smoke` (default model `gpt-4o-mini`).
- `AXIOM_SMOKE_ANTHROPIC_KEY` — enables `anthropic_live_smoke` and
  `anthropic_live_smoke_tool_round_trip` (default model `claude-3-5-haiku-latest`).

Optional overrides (no code change needed as default models age): `AXIOM_SMOKE_OPENAI_MODEL`,
`AXIOM_SMOKE_ANTHROPIC_MODEL`, `AXIOM_SMOKE_OPENAI_BASE_URL`, `AXIOM_SMOKE_ANTHROPIC_BASE_URL`.

Secrets discipline: keys are read from the environment at test runtime only, never written to any
file, never committed, and never printed; failures print error status codes only — the provider
error layer already omits response bodies, headers, and URLs. Before every release, run:

```sh
AXIOM_SMOKE_OPENAI_KEY=… AXIOM_SMOKE_ANTHROPIC_KEY=… cargo test -p axiom-agent-providers --test smoke_live
```

## Provider bridges

A host-driven provider is registered with `Runtime::register_provider_bridge(BridgeConfig { id })` (or
the binding equivalent). Duplicate or empty IDs fail with `invalid_argument`.

Each provider attempt:

1. Allocates a new `RequestId`, registers a bounded data channel (capacity `event_capacity`, minimum
   1) and an independent completion signal, then emits `provider.request {request_id, provider_id,
   request}`. `request.messages` carries user image parts verbatim (inline base64, bounded by the
   `MAX_*` limits); the bridge host must map or reject them and complete with a `ProviderError` when
   unsupported (which becomes `provider_error` without a text retry).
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

## Writing a host provider bridge for another protocol

The runtime ships two built-in providers, `openai-compatible` (Chat Completions) and `anthropic`
(Messages); adding another built-in kind requires an explicit contract amendment. Protocols beyond
those two are out of scope for this release: custom protocols use the host provider bridge or the
Rust `Provider` trait. This section is a host-facing recipe for adapting a third HTTP/SSE protocol
into `StreamChunk` values over the bridge described above. It is protocol-agnostic and intentionally
not a maintained example adapter.

### When to use it

Use this recipe when the upstream protocol is neither Chat Completions nor Messages. The split is:

- **Runtime owns**: retry scheduling and backoff, cancellation, bounded backpressure, event backfill,
  and the no-replay-after-host-visible-delta rule.
- **Host adapter owns**: protocol translation only — build the upstream request, decode the stream,
  map events to `StreamChunk`, and classify errors faithfully. Do not add your own retry loop and do
  not emit after cancellation.

Rust hosts do not need a bridge: implement `Provider`
([`crates/axiom-core/src/traits.rs`](../crates/axiom-core/src/traits.rs)) and register it with
`Runtime::register_provider`. Non-Rust hosts have only the bridge trio (`register_provider_bridge`,
`provider_emit`, `provider_complete`), so they must write the adapter.

### Lifecycle

1. Register once with `Runtime::register_provider_bridge(BridgeConfig { id })` (or the binding
   equivalent). Duplicate or empty IDs fail with `invalid_argument`.
2. Each provider attempt emits `provider.request {request_id, provider_id, request}`. A retry is a new
   attempt with a new `RequestId` and the same `request`, so handle each `RequestId` independently.
3. Build the upstream request from `ChatRequest {model, messages, tools, params}`
   ([`crates/axiom-core/src/model.rs`](../crates/axiom-core/src/model.rs)).
4. Emit chunks with `provider_emit(request_id, chunk)` and settle the attempt exactly once with
   `provider_complete(request_id, None | Some(error))`.

### SSE parsing rules

The built-in decoders share the same robustness bar; a bridge adapter must match it
(`AGENTS.md` §4.2):

- Buffer raw bytes before decoding as UTF-8: chunks may split a multi-byte character.
- Frame on blank lines; handle LF, CRLF, and bare CR line endings, comments (`:`), multi-line `data`
  fields, and multiple frames arriving in one chunk.
- Ignore heartbeats and unknown non-error events.
- Treat a malformed known frame, an error event, an unclosed tool block, a stream ending mid-frame,
  and EOF before the protocol's terminal marker as `provider_error`; never treat a truncated stream as
  success.
- Emit no terminal `finish` until the upstream end marker has been read.

[`crates/axiom-providers/src/sse.rs`](../crates/axiom-providers/src/sse.rs) is the tested reference
decoder; adapt or port its logic. Streaming fixtures and byte-boundary/chunking tests live under
[`crates/axiom-providers/tests/`](../crates/axiom-providers/tests/), with sourcing conventions in
[`fixtures/README.md`](../crates/axiom-providers/tests/fixtures/README.md).

### Chunk mapping

Map upstream events into the five public bridge variants (`StreamChunk::AnthropicBlocks` is internal
and rejected over a bridge with `invalid_argument`):

- **Text / reasoning** → `text_delta {delta}` / `reasoning_delta {delta}`.
- **Tool calls** → `tool_call_delta {index, id?, name?, arguments_delta}`. Keep a stable `index` per
  call; `id` and `name` may arrive once while arguments stream as deltas. The runtime assembles
  id/name/arguments by `index` and parses the arguments once at the final frame. Empty arguments are
  treated as `{}`; missing or duplicate call IDs, or arguments that are not a valid JSON object, fail
  the call with `provider_error` and never execute half a call.
- **Usage** → `usage {input_tokens, output_tokens}` as a single cumulative snapshot: the last snapshot
  wins for the iteration, and unreported usage counts as 0. Emit usage before `finish`.
- **Finish** → `finish {reason: stop | tool_calls | length | other}`, exactly once and only after the
  upstream end marker. The runtime stages `finish` until `provider_complete(request_id, None)`
  delivers it; completing without a queued `finish` is a protocol failure (`provider_error`).

### Queue and backpressure

- `provider_emit` is non-blocking and pushes into a bounded channel (capacity `event_capacity`,
  minimum 1).
- On `invalid_state` with message `provider_queue_full`, yield asynchronously (for example sleep for
  a tick or await a scheduler turn) and resend the same chunk. Never drop chunks and never busy-wait.
- Unknown or revoked requests return `not_found`; a chunk after `finish` returns `invalid_state`
  ("provider stream already finished").

### Completion and teardown

- `provider_complete(request_id, None | Some(error))` removes the request ID and drains chunks
  already accepted by the channel before settling.
- After an accepted `finish`, no further chunks are accepted. Completion removes the ID, so late or
  duplicate `provider_emit` and `provider_complete` calls return `not_found`.
- Turn cancellation or termination revokes all bridge requests for that turn; stop the corresponding
  producer on `turn.completed`, `turn.failed`, or `turn.cancelled` and on cancellation.
- Never synchronously wait for a long-running producer inside the task that pumps the session event
  stream.

### Error classification

- Map HTTP `429`, HTTP `5xx`, and network failures to a retryable `ProviderError` (`status`,
  `network`, optional `retry_after_ms` from a valid numeric `Retry-After` header in seconds). The
  runtime's retry policy then applies the backoff rules in "Retry and failure policy" above.
- Other HTTP statuses (for example `400` or `401`) and protocol errors are not retried; report them
  as `ProviderError` with `status` set (for HTTP) or as plain protocol errors.
- Never include response bodies, URL query strings, or headers in error messages.
  `ProviderError` serializes with fixed `code: "provider_error"` plus the optional classification
  fields.

### No-replay rule

The runtime enforces "never replay after a host-visible delta event" (frozen decision #9): a stream
may be reopened only before the first host-visible delta event is emitted. Chunks that produce no
event (usage, tool-call deltas, finish) stay internal to the assembler and do not block reopening;
once a delta event has been emitted, a failure ends the turn with `turn.failed` and no replay.
Bridge adapters therefore need not implement retries at all — only classify errors faithfully and
let the runtime decide.

### Minimal pseudo-code skeleton

Protocol-agnostic illustration, not a maintained example:

```text
on provider.request(req_id, request):
  spawn producer:
    upstream = build_upstream_request(request)
    try:
      for event in sse_decode(open_stream(upstream)):
        for chunk in map_event(event):        # text / reasoning / tool_call / usage
          emit_with_retry_yield(req_id, chunk)
      emit_with_retry_yield(req_id, Finish { reason })
      provider_complete(req_id, None)
    catch err:
      provider_complete(req_id, Some(classify(err)))
  where emit_with_retry_yield retries the same chunk after an async yield on
  provider_queue_full; cancellation stops the producer.
```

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
