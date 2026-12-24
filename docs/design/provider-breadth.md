# Design: provider breadth strategy

> Status: proposal (spike output). Delete this file after the decision is
> implemented or superseded (AGENTS.md §6).

This is a decision framework, not an implementation plan. It records the current
provider surface, the cost of each direction, and the questions the maintainer must
answer before any provider work is scheduled. No source, schema, test, or release
file is changed by this document.

## Problem and positioning

AxIom's runtime talks to models through one narrow trait, `Provider`
(`crates/axiom-core/src/traits.rs:42-52`): `id()` plus an async `stream_chat` that
returns a `ChunkStream` and leaves retry and cancellation semantics to the runtime.
Two protocol adapters are built in: OpenAI-compatible Chat Completions and Anthropic
Messages (`crates/axiom-providers/src/lib.rs:19-26`). Everything else is handled by
either a host-supplied Rust `Provider` (`Runtime::register_provider`,
`crates/axiom-runtime/src/runtime.rs:328-350`) or a host-driven provider bridge
(`Runtime::register_provider_bridge`, `crates/axiom-runtime/src/runtime.rs:353`).

Only hosts whose upstream protocol is *neither* Chat Completions nor Messages pay
the bridge tax today: they configure nothing on the Rust side and instead translate
their upstream protocol into `StreamChunk` wire values on the host side
(`crates/axiom-core/src/model.rs:421-444`). That translation is not small. A bridge
adapter author must implement, on their own:

- **SSE decoding** with the same robustness the built-ins have: arbitrary byte
  boundaries, CRLF, comments, multi-line `data`, split UTF-8 characters, multiple
  frames per chunk, heartbeats, truncation detection (AGENTS.md §4.2 line 280).
- **Tool-call delta assembly**: emit `tool_call_delta {index, id?, name?,
  arguments_delta}` such that the runtime can assemble id/name/arguments by index
  and parse arguments once at the final frame; empty arguments become `{}`; missing
  or duplicate IDs and non-object arguments fail with `provider_error`
  (AGENTS.md §2.4 line 152).
- **Usage and finish mapping**: a single `usage` before `finish`, using the last
  cumulative snapshot per iteration (AGENTS.md §2.4 line 153), and exactly one
  `finish` only after the upstream end marker is read (AGENTS.md §4.2 line 281).
- **Protocol error classification** into `ProviderError` (`status`, `network`,
  `retry_after_ms`; `crates/axiom-core/src/error.rs:165-169`) so the runtime's
  retry policy can classify 429/5xx/network failures (AGENTS.md line 62, decision
  #9; `crates/axiom-core/src/error.rs:213`).
- **Bridge control rules**: bounded queue with `provider_queue_full` retry-on-yield
  (`crates/axiom-runtime/src/bridge.rs:53-83`), `finish` staged until successful
  `complete(null)` (`crates/axiom-runtime/src/bridge.rs:115-143`), completion
  without `finish` is a protocol failure (AGENTS.md §2.4 lines 183-185).

The runtime still owns retry scheduling, cancellation, backpressure, event
backfill, and the no-replay-after-host-visible-delta rule (decision #9,
AGENTS.md line 62) for bridge providers; the host adapter owns the protocol
adapter half only. The question this document asks is whether that half should
remain host-side, be documented as a recipe, or become a shipped adapter.

Positioning boundary: "support a hosted protocol" (translate a vendor HTTP/SSE
stream into chunks) is distinct from "ship an inference engine". `README.md:52`
states: "AxIom deliberately ships no UI, sandbox, RAG pipeline, database, MCP
implementation, or local inference." Adding a client adapter for a hosted API does
not imply local inference, model download, or embedding a serving runtime; any
proposal that crosses that line contradicts a stated non-goal.

## Current state and stated non-goals

- **Frozen decision #8** (`AGENTS.md:61`): "Built-in Providers are only
  `openai-compatible` (Chat Completions) and `anthropic` (Messages); custom
  providers use the Rust `Provider` trait or a bridge".
- **Closed enum**: `ProviderKind` has exactly two variants
  (`crates/axiom-core/src/config.rs:60-67`), embedded in `ProviderConfig.kind`
  (`crates/axiom-core/src/config.rs:69-81`) and in the generated schema
  (`schema/config.v1.json:277-278,322-329`, description "Built-in provider kinds
  (frozen decision #8)"). `build_provider` exhaustively matches the two variants
  (`crates/axiom-providers/src/lib.rs:19-26`). Validation in
  `validate_provider_config` (`crates/axiom-core/src/config.rs:280-326`) rejects
  bad IDs/URLs/headers and Anthropic-only `preserve_thinking` (`:320-324`).
- **Built-in adapters**: `OpenAiCompatible` (`crates/axiom-providers/src/openai.rs:31`)
  and `Anthropic` (`crates/axiom-providers/src/anthropic.rs:31`) share
  `SseDecoder` (`crates/axiom-providers/src/sse.rs:18-30,86`), HTTP helpers
  (`crates/axiom-providers/src/http.rs:19-83`), and `RetryPolicy`
  (`crates/axiom-providers/src/retry.rs:9-31`).
- **Bridge wire surface**: `StreamChunk` has five public wire variants
  (`text_delta`, `reasoning_delta`, `tool_call_delta`, `usage`, `finish`) plus the
  internal-only `AnthropicBlocks`, which is excluded from bridges
  (`crates/axiom-core/src/model.rs:421-444`; rejected in
  `crates/axiom-runtime/src/bridge.rs:54-58`).
- **Rust registration path**: a Rust host implements `Provider` and calls
  `Runtime::register_provider(Arc<dyn Provider>)` (`crates/axiom-runtime/src/runtime.rs:328-350`);
  duplicate IDs are rejected. This path is not available to non-Rust hosts: the
  C ABI exports only `axiom_provider_register_bridge`, `axiom_provider_emit`, and
  `axiom_provider_complete` (`include/axiom/axiom.h:225-243`;
  `crates/axiom-capi/ABI.md:40-43`), and the Node/Electron surface exposes the same
  bridge trio (AGENTS.md §4.3 line 292). So a non-Rust host cannot add a provider
  without writing a bridge adapter.
- **Stated non-goals**: `README.md:52` (no UI, sandbox, RAG pipeline, database,
  MCP implementation, or local inference; echoed in `docs/architecture.md:8`).
  `README.md:67-73` lists exactly the two built-ins plus "Custom | Rust `Provider`
  trait or host provider bridge".
- **Documentation of the bridge**: `docs/providers.md` documents the two built-in
  protocols, retry policy, and the bridge control protocol, but gives no
  host-side recipe for adapting a third HTTP/SSE protocol into chunks, and no
  example adapter exists (`crates/axiom-providers/tests/fixtures/README.md` covers
  only the two protocols).

## Requirements and evaluation criteria

Any choice must satisfy these criteria; they follow from the frozen contract and
existing conventions:

1. **Runtime owns control semantics**: retry scheduling, cancellation, bounded
   backpressure, event backfill, and the no-replay-after-host-visible-delta rule
   stay in the runtime (decision #9, `AGENTS.md:62`; §2.4 lines 183-185). A new
   adapter must not add its own retry loop or emit after cancellation.
2. **Core stays protocol-neutral**: provider-specific request/response shapes do
   not leak into `axiom-core` beyond the existing `Provider` trait, `ChatRequest`,
   and `StreamChunk` (`crates/axiom-core/src/traits.rs:42-52`;
   `crates/axiom-core/src/model.rs:412-444`).
3. **Maintenance cost is explicit**: each adapter carries fixtures, upstream
   protocol drift tracking, and byte-boundary/error tests (AGENTS.md §4.2 lines
   280-285).
4. **Schema and contract clarity**: a change to `ProviderKind` is a change to the
   frozen config schema (`schema/config.v1.json:322-329`). Whether that is additive
   within `schema_version = 1` or requires a bump is unresolved; see Requirements
   criterion 5 and Open question 4.
5. **API compatibility**: `AGENTS.md:207` states "adding fields is compatible;
   breaking changes bump `abi_version` (ABI) or `schema_version` (event/wire
   protocol); error codes are add-only." It does not explicitly classify adding an
   enum value to an input schema; treat that as a question, not an assumption.
6. **Parity across surfaces**: Rust, C/C++, Qt, Node/Electron, and Tauri must not
   drift. The C ABI is the sole cross-language boundary (AGENTS.md §2.5 line 196
   onward); Rust-only options are acceptable only if their availability is
   documented as Rust-only.
7. **Security and redaction**: API keys and custom headers remain backend-only;
   errors never include response bodies, URL query strings, or headers
   (AGENTS.md §4.2 line 278; §4.4); observability records allow-listed metadata
   only.
8. **Release and packaging rules**: new crates must fit `release/names.json`,
   `scripts/release.mjs`, and published crates are ordered core → providers →
   runtime → capi → tauri (AGENTS.md §5.4); adding a crate touches hard-coded
   crate lists (`scripts/release.mjs:128-139,194-198`;
   `scripts/publish.mjs:41`) and the uniform naming decision #10
   (`AGENTS.md:63`).
9. **Test hygiene**: tests use sanitized fixtures, raw byte streams, and local
   random-port HTTP servers; no real network, accounts, or keys (AGENTS.md §4.2
   line 285; §4.4).
10. **Minimal surface**: given decision #8 and the README non-goals, the default
    is to add surface only for demonstrated demand.

## Options considered

Coarse effort assumes one engineer familiar with the codebase; blast radius lists
the files/crates a change would touch.

| Option | Description | Coarse effort | Blast radius | Trade-offs |
|---|---|---|---|---|
| **A. Keep #8 closed; publish bridge recipe** | No behavior change. Add a host-facing "writing an adapter" section/guide to `docs/providers.md` (and link from `README.md` if desired), optionally with a small keyless example adapter in `examples/`. | S (1–2 days docs; +2–3 days for an example adapter) | `docs/providers.md`, optionally `README.md` and a new `examples/<adapter>` directory. No schema, crate, or runtime change. | Cheapest, preserves the frozen contract and minimal core; non-Rust hosts still must write and maintain their own translation; each host repeats the same SSE/tool-call assembly work. |
| **B. Add one new built-in kind** | Amend decision #8 and `ProviderKind` (e.g. an "/responses"-style API or another vendor); implement a new adapter in `axiom-providers`; regenerate schema; update docs/tests. | M–L per adapter (~1–2 weeks: 600–1200 LOC adapter similar to `anthropic.rs`, + fixtures and streaming tests) | `AGENTS.md:61` and §4.2; `crates/axiom-core/src/config.rs:60-67,280-326`; `schema/config.v1.json`; `crates/axiom-providers/src/lib.rs:19-26` + new module; `crates/axiom-providers/Cargo.toml` description; `docs/providers.md`; `README.md:67-73`; tests/fixtures; possibly `docs/architecture.md`. | Best out-of-box UX for that protocol on every surface (C ABI, Node, Tauri inherit automatically); reopens a frozen decision; ongoing upstream-drift and fixture maintenance lives in the project; requires schema/contract decision. |
| **C. Optional adapter crates** | New crate(s) such as `axiom-providers-<x>` implementing `Provider`, consumed by Rust hosts via `register_provider`. Does not add a `ProviderKind` value, so `ProviderConfig` still cannot select it. | S–M per crate initially (~3–5 days), plus release plumbing; no schema change | New `crates/axiom-providers-<x>` + root `Cargo.toml` members/workspace deps (`Cargo.toml:3,10-12`); `release/names.json` candidates; `scripts/release.mjs:128-139,194-198`; `scripts/publish.mjs:41`; `AGENTS.md:63` decision #10 and §1.2 table; docs. | Keeps core enum frozen and isolates maintenance in an optional crate; still requires a decision #8 interpretation (is an optional crate a "built-in Provider"? config cannot select it) and decision #10 amendment; Rust-only unless each host wires the crate or bridges; every added published crate expands the release matrix. |
| **D. C ABI adapter registry (or declare out of scope)** | Extend the C ABI so non-Rust hosts can register a native adapter rather than translating to chunks; or formally record provider breadth beyond the two built-ins as out of scope and change nothing further. | L for a new ABI (design + C/C++/Qt/Node/Tauri parity + `abi_version` decision); XS for explicit out-of-scope record | New ABI functions in `crates/axiom-capi`, `include/axiom/axiom.h`, `ABI.md`, bindings, parity tests; or, for out-of-scope, docs only. | A new ABI increases the stable cross-language contract and parity burden substantially for a problem that the bridge already solves; "out of scope" is honest but gives hosts no better recipe than option A. |

Summary of trade-offs:

- **A** and **D (out-of-scope)** preserve the frozen contract and cost almost
  nothing; they leave translation work with hosts.
- **B** maximizes reach across surfaces and follows how the two existing adapters
  landed, at the cost of reopening decision #8 and taking on permanent maintenance.
- **C** is the middle ground for Rust-first consumers, but it still needs an
  interpretation of #8/#10 and does not serve C/Node/Qt/Tauri hosts without
  additional work.
- **D (ABI registry)** is the most expensive and should be considered only if
  non-Rust hosts repeatedly need native adapters that cannot be expressed as a
  bridge recipe.

## Recommendation

**No concrete demand found.** Repository evidence does not show any target user
asking for a specific third protocol. The only mentions of other vendors in the
tree are negative validation tests that use `"gemini"` as an invalid `kind`
(`crates/axiom-core/tests/contracts.rs:112`;
`crates/axiom-capi/tests/ffi.rs:170`). There is no issue reference, roadmap entry,
doc, or example requesting an additional protocol.

Given that, the recommendation is **conditional and ordered**:

1. **If decision #8 is still intentional (minimal built-in surface) and no named
   customer protocol exists: choose Option A now.** Keep `ProviderKind` closed,
   add a host-facing bridge-recipe section to `docs/providers.md` (outline below),
   and leave the code untouched. If a concrete need arises later, revisit B or C.
2. **If a named target-user protocol exists and must work on every surface
   (including C/Node/Qt/Tauri) with zero host code: choose Option B**, but only
   after the maintainer explicitly approves amending decision #8 and resolves the
   `ProviderKind`/schema-version question (Open questions 1 and 4). Do not start
   B speculatively from this document.
3. **If the demand is Rust-only: consider Option C**, accepting the release and
   naming amendments it requires. Do not choose C without those amendments,
   because `release/names.json` and decision #10 enumerate the crate set.
4. **Do not pursue Option D's ABI registry** unless a non-Rust host requirement
   rules out both bridge recipes and per-host Rust crates; prefer the explicit
   out-of-scope record over new ABI surface.

This document does not recommend B in the absence of demand, and any B work must
come back through a decision to amend `AGENTS.md` first.

## If a new built-in adapter is chosen

This section is conditional and applies only if the maintainer selects Option B.

### Scope and contract amendments

Required changes, in dependency order:

1. **Decision #8** (`AGENTS.md:61`): replace the closed list with an explicit
   amendment recording the new protocol and its endpoint/transport, e.g. "Built-in
   Providers are `openai-compatible` (Chat Completions), `anthropic` (Messages),
   and `<new-kind>` (`<protocol>`); custom providers use the Rust `Provider` trait
   or a bridge." Also extend §4.2 (the protocol bullet at `AGENTS.md:282-283`)
   with that adapter's request/response, usage, and finish mapping.
2. **`ProviderKind`** (`crates/axiom-core/src/config.rs:60-67`): add a variant with
   its serde rename. Because `build_provider` matches exhaustively
   (`crates/axiom-providers/src/lib.rs:19-26`), the compiler enforces the new arm.
3. **Validation** (`crates/axiom-core/src/config.rs:280-326`): add only
   protocol-specific checks if genuinely needed (cf. Anthropic
   `preserve_thinking` at `:320-324`); reject cross-kind misuse with
   `invalid_argument`.
4. **Schema regeneration**: run
   `cargo run -p axiom-agent-core --example export_schema` and commit the diff to
   `schema/config.v1.json` (`$defs.ProviderKind` at lines 322-329), then
   `--check`. Resolve Open question 4 before merging.
5. **`build_provider` arm**: construct the new adapter after
   `validate_provider_config` (`crates/axiom-providers/src/lib.rs:19-26`).
6. **Adapter module**: new `crates/axiom-providers/src/<kind>.rs` reusing
   `SseDecoder`, HTTP helpers (`crates/axiom-providers/src/http.rs`), and
   `RetryPolicy`; no retries inside the client (AGENTS.md §4.2 line 284).
7. **User-facing docs**: `docs/providers.md` (configuration table kind list,
   protocol section, retry notes), `README.md:67-73` (supported-providers table),
   and `docs/architecture.md` if it enumerates providers.
8. **Tests and fixtures**: see "Test strategy". No source change is made by this
   document.

Out of scope for B: local inference, model discovery/listing, MCP, or any feature
listed in `README.md:52`.

### Maintenance and fixture requirements

Per AGENTS.md §4.2 (lines 280-285) and existing practice
(`crates/axiom-providers/tests/streaming.rs:20-29`,
`crates/axiom-providers/tests/fixtures/README.md`), a built-in adapter must ship
with:

- **Sanitized fixtures** under `crates/axiom-providers/tests/fixtures/`: a text
  stream, a tool-call stream (interleaved parallel tools if the protocol allows),
  and failure variants (malformed known frame, error event, truncated stream,
  missing terminal marker). Fixtures must be hand-built or sanitized from public
  protocol examples with synthetic IDs/tokens/signatures; no accounts or keys
  (`fixtures/README.md`).
- **Protocol-equivalence tests** (raw byte streams): whole-payload, byte-by-byte,
  and mixed chunking must yield identical `StreamChunk` sequences
  (`streaming.rs:266-391` shows the SSE decoder pattern;
  `streaming.rs:393` tests chunking equivalence at the HTTP layer).
- **Request-shape tests**: endpoint path, auth header, content type,
  streaming/usage request flags, reserved-key rejection for `params.extra`, tool
  schema mapping, and message-role mapping, mirroring
  `streaming.rs:393,464,657`.
- **Tool-call interleaving across indices**, parse-once-at-final-frame behavior,
  empty arguments, duplicate/missing IDs (AGENTS.md §2.4 line 152).
- **Trailing usage and finish semantics**: usage before a single finish, emitted
  only after the end marker; duplicate/early finish handling.
- **Signature send-back if applicable** (Anthropic-style signed blocks), guarded by
  explicit opt-in (cf. `streaming.rs:819`).
- **Retry boundaries**: 401 no-retry, 429/503/connection-error classification,
  `Retry-After` lower bound, capped exponential backoff with injected jitter, and
  no-replay-after-host-visible-delta (shared `RetryPolicy` tests in
  `crates/axiom-providers/tests/retry.rs:17-82`).
- **Cancellation**: server receives no further requests after cancel, and idle
  timeouts classify as retryable network errors
  (`streaming.rs:991,1039,1073`).
- **Redirect refusal and redaction**: no redirect following
  (`streaming.rs:957`); error messages contain no response bodies, query strings,
  or headers; config debug output redacts keys/headers
  (`crates/axiom-core/src/config.rs:83-90`).
- **Config validation test**: extend `build_provider_validates_configuration`
  (`streaming.rs:1109`) and core contract tests for the new kind.
- **Upstream drift tracking**: fixtures are the source note for protocol changes;
  maintainers must monitor the upstream streaming/event spec and update fixtures
  and mappings when it changes.

### Release and packaging impact

- Existing crate changes only (no new crate): `axiom-agent-providers` description
  in `crates/axiom-providers/Cargo.toml` ("OpenAI-compatible and Anthropic…")
  should mention the new protocol; no `release/names.json` change is needed.
- `scripts/release.mjs` stages five hard-coded crates
  (`scripts/release.mjs:128-139,194-198`) and `scripts/publish.mjs` publishes the
  same five in order (`scripts/publish.mjs:41`). No change is needed if the adapter
  lives inside `axiom-agent-providers`.
- Publish order remains core → providers → runtime → capi → tauri (AGENTS.md
  §5.4, `AGENTS.md:391-404` region); no new crates means no ordering change.
- The C ABI, Node/Electron, Tauri, and Qt adapters gain the new kind
  automatically through `ProviderConfig.kind` and `build_provider`; no binding code
  should add its own protocol dictionary (AGENTS.md §4.1).
- `export_schema --check` is part of `release.mjs --stage`
  (`scripts/release.mjs:156`), so the schema diff must be committed before staging.

## If the bridge recipe is chosen

This section is conditional and applies if the maintainer selects Option A (or
C with a bridge fallback for non-Rust hosts). It is a documentation design
outline, not the guide itself.

### What host-side adapter authors need (documentation outline)

Proposed new section in `docs/providers.md` ("Writing a host provider bridge for
another protocol"), covering:

1. **When to use it**: protocols other than Chat Completions and Messages; the
   runtime keeps retry/cancel/backpressure; the host owns protocol translation.
   Note that Rust hosts can instead implement `Provider` and call
   `register_provider` (`crates/axiom-runtime/src/runtime.rs:328-350`).
2. **Lifecycle**: `register_provider_bridge(BridgeConfig { id })`; the runtime
   emits `provider.request {request_id, provider_id, request}` per attempt (a
   retry gets a new `RequestId`); build an upstream request from
   `ChatRequest {model, messages, tools, params}` (`crates/axiom-core/src/model.rs:412-419`);
   emit chunks with `provider_emit`; settle with `provider_complete`.
3. **SSE parsing rules**: buffer bytes before decoding; frame on blank lines;
   handle CRLF, comments, multi-line `data`, split UTF-8, multiple frames per
   chunk; ignore heartbeats and unknown non-error events; treat malformed known
   frames, error events, unclosed tool blocks, and EOF before the terminal marker
   as errors (AGENTS.md §4.2 line 280). A tested reference implementation exists
   in `crates/axiom-providers/src/sse.rs` and can be adapted or ported.
4. **Chunk mapping**:
   - text/reasoning deltas → `text_delta` / `reasoning_delta`
     (`crates/axiom-core/src/model.rs:423-429`);
   - tool calls → `tool_call_delta {index, id?, name?, arguments_delta}`
     (`:430-435`), keeping a stable `index` per call; id/name may arrive once
     and arguments as deltas; the runtime assembles by index and parses arguments
     once at the final frame; empty arguments are `{}`; duplicate/missing IDs or
     non-object arguments fail the call with `provider_error` (AGENTS.md §2.4
     line 152);
   - usage → a single cumulative snapshot, last snapshot wins per iteration, zero
     when unreported (AGENTS.md §2.4 line 153);
   - finish → `finish {reason: stop|tool_calls|length|other}`
     (`crates/axiom-core/src/model.rs:371-379,439-441`), staged by the runtime
     until `provider_complete(null)`; completion without `finish` is a protocol
     failure; emit usage before finish (AGENTS.md §4.2 line 281).
5. **Queue and backpressure**: `provider_emit` is non-blocking; on
   `invalid_state` with message `provider_queue_full`
   (`crates/axiom-runtime/src/bridge.rs:77`) yield asynchronously and resend the
   same chunk; never drop or busy-wait (AGENTS.md §2.4 line 184).
6. **Completion and teardown**: `provider_complete(request_id, None | Some(error))`
   drains accepted chunks before settling; after `finish` no more chunks are
   accepted; late/duplicate calls return `not_found`; stop the producer on turn
   terminal state and never synchronously wait for the producer inside the stream
   pump (AGENTS.md §2.4 line 185; `docs/providers.md` "Provider bridges").
7. **Error classification**: map HTTP 429/5xx and network failures to retryable
   `ProviderError` (`status`, `network`, `retry_after_ms`) so the runtime's
   `RetryPolicy` handles backoff; other statuses are not retried; never put
   response bodies, query strings, or headers in error messages (AGENTS.md §4.2
   line 278; `crates/axiom-core/src/error.rs:165-213`).
8. **No-replay rule**: the runtime enforces "never replay after a host-visible
   delta event" (decision #9, `AGENTS.md:62`); host adapters need not implement
   retries at all — only report errors faithfully.
9. **Minimal pseudo-code skeleton** (protocol-agnostic):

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

10. **Example**: recommend a small, keyless example adapter (local fake server in
    an example or `tests`-style demo) only if the maintainer wants executable
    documentation; otherwise a pointer to `sse.rs` and the fixture-driven tests is
    enough. Where it could live: `examples/<provider>-bridge/` (independent
    workspace, not published) or a doc-only skeleton in `docs/providers.md`.

## Risks and trade-offs

- **Maintenance burden (B/C)**: every shipped adapter adds permanent code,
  fixtures, and tests. `anthropic.rs` (622 lines) and `streaming.rs` (1100+ lines)
  show the real cost of one protocol; a third adapter repeats that cost and grows
  with each upstream change.
- **Upstream protocol drift (B/C)**: streaming event names, usage fields, tool
  delta shapes, and end markers change without version bumps in practice; fixtures
  become stale and tests can pass against obsolete samples
  (`crates/axiom-providers/tests/fixtures/README.md`).
- **Fixture sourcing without real keys (B/C)**: fixtures must be synthetic or
  sanitized from public docs; capturing new protocol shapes without accounts may
  lag behind production behavior, increasing the risk of untested edge cases.
- **Surface bloat / stated non-goals (B)**: a new built-in kind invites follow-on
  requests for more vendors, model listing, embeddings, or local servers; the last
  contradict `README.md:52`. Each new kind also expands `docs/providers.md`,
  README, schema, and config surface.
- **Frozen-contract cost (B/C)**: re-opening decision #8 requires a
  maintainer-approved change to the contract (`AGENTS.md:61`); C also touches
  decision #10's uniform crate set (`AGENTS.md:63`) and release scripts. The
  schema-version classification of a new enum value is unresolved (Open question
  4).
- **Bridge-recipe cost (A)**: hosts still write and maintain their own SSE/tool
  assembly; documentation can drift from runtime behavior; non-Rust hosts repeat
  the same work per project. This is the cost decision #8 deliberately accepted.
- **Parity risk (C)**: a Rust-only crate creates an expectation gap across
  surfaces; non-Rust hosts still need a bridge adapter, so the recipe work from A
  is still needed for them.
- **ABI risk (D)**: a native adapter registry adds stable cross-language surface
  and parity obligations far exceeding the current bridge trio.

## Test strategy

No tests are added or changed by this document. Tests exist only for the two
current built-ins (`crates/axiom-providers/tests/streaming.rs`, `retry.rs`) and
the bridge (`crates/axiom-runtime/tests/bridge.rs`). If the maintainer chooses
**Option B**, the following concrete tests/fixtures are required in the same PR
(or a follow-up before enabling the kind):

- **Unit/decoder equivalence**: raw byte streams in `streaming.rs`-style tests,
  whole/byte-by-byte/mixed chunking producing identical chunks; malformed frame,
  error event, truncated stream, and missing terminal marker cases.
- **Local server adaptation**: `start_server` helper pattern in
  `streaming.rs:96` over a loopback random port (no real network); request shape
  assertions; response error mapping; redirect refusal (`streaming.rs:957`);
  idle timeout (`streaming.rs:1039,1073`); cancellation stops the server receiving
  more requests (`streaming.rs:991`).
- **Tool-call interleaving**: parallel tool calls across indices, empty
  arguments, missing/duplicate IDs, non-object arguments; signature send-back if
  the protocol has signed reasoning (`streaming.rs:464,819`).
- **Trailing usage/finish**: usage before a single finish, usage snapshot
  semantics, no early finish.
- **Retry classification**: shared `RetryPolicy` table tests
  (`crates/axiom-providers/tests/retry.rs:17-82`) plus binding of 401 no-retry and
  429/503/connection-error to the new adapter's error mapping; fixed clock and
  jitter, no real waits.
- **Redaction assertions**: sentinel strings in API key/custom header/prompt/body;
  assert they never appear in error strings, `Debug` output, logs, or
  `diagnostic` events (AGENTS.md §4.4; cf.
  `crates/axiom-core/src/config.rs:83-90`).
- **Fixtures**: at least `text`, `tool`, and failure variants under
  `crates/axiom-providers/tests/fixtures/`, synthetic and account-free, listed in
  `fixtures/README.md`.
- **Config/schema**: `ProviderKind` round-trip and invalid-kind rejection
  (`crates/axiom-core/tests/contracts.rs:112`), `build_provider` validation
  (`streaming.rs:1109`), and `export_schema --check`.

For **Option C**, the same suite lives in the new crate's `tests/`, adapting the
`streaming.rs` harness; the C/Node/Qt/Tauri surfaces have no new tests because
they cannot select the crate via config (they would exercise the bridge, whose
tests already exist in `crates/axiom-runtime/tests/bridge.rs`).

For **Option A**, no new runtime tests are required; only doc accuracy review (and
optional example-adapter smoke tests if an example is added). Do not describe
tests for B/C as existing until implemented.

## Open questions for maintainer sign-off

1. **Is decision #8 still intentional?** (Closed built-in list of two providers.)
   Recommended answer: **Yes, keep closed for now**; it matches `README.md:52` and
   the minimal-surface posture. Reopen only with a named demand.
2. **Which protocol (if any) is requested by target users?**
   Recommended answer: **None identified in the repository** — no evidence of
   concrete demand was found (only `"gemini"` used as an invalid-kind test case in
   `crates/axiom-core/tests/contracts.rs:112` and
   `crates/axiom-capi/tests/ffi.rs:170`). Until a specific named protocol and
   user segment are confirmed, do not pick a vendor or start Option B.
3. **For a hypothetical third protocol, must it work on C/Node/Qt/Tauri hosts or
   is Rust-only acceptable?**
   Recommended answer: If demand is Rust-only, Option C; if every surface must
   select it from config, Option B is the only option that reaches all surfaces
   without host code.
4. **Is adding a `ProviderKind` enum value additive within config v1, or does it
   need a schema/version decision?** `AGENTS.md:207` covers added fields and
   breaking changes but does not explicitly classify new enum values in an input
   schema. Recommended answer: **treat as requiring explicit maintainer ruling**
   and record it in the decision amendment before Option B; do not assume
   additive. (STOP condition for this spike if B were recommended.)
5. **If Option A is chosen, is a documented recipe enough, or should a small
   keyless example adapter ship?**
   Recommended answer: Recipe first in `docs/providers.md`; add an example only if
   a host asks for one, to avoid maintaining executable sample code.
6. **If Option C is chosen, are new published crates acceptable under decision #10
   and the release matrix?**
   Recommended answer: Not by default; would require amending decision #10,
   `release/names.json`, `scripts/release.mjs`, and `scripts/publish.mjs` — only if
   Rust-only demand justifies the release surface.
7. **Should provider breadth beyond the two built-ins be formally declared out of
   scope in `README.md`/`docs/providers.md`?**
   Recommended answer: **Yes for this cycle**, phrased as "custom protocols use
   the bridge or the Rust `Provider` trait", aligned with `README.md:52` and
   decision #8.
8. **Who owns fixture freshness if a built-in adapter is added?**
   Recommended answer: the same maintainer/contributor who owns the adapter;
   fixtures are updated against public protocol documentation with each upstream
   change, recorded in `fixtures/README.md`.
