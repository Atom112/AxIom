# Design: context budget and history compaction

> Status: proposal (spike output). Delete this file after the implementation
> described here lands (AGENTS.md §6).

## Problem and positioning

Every request the runtime builds concatenates the session system prompt, extension prompt fragments, the full committed history, and the staged messages of the current turn (`crates/axiom-runtime/src/turn.rs:462-466`). Nothing bounds the size of that request. `AgentProfile.max_iterations` (`crates/axiom-core/src/config.rs:339-357`) bounds the number of iterations, and `GenerationParams.max_tokens` (`crates/axiom-core/src/model.rs:383-397`) bounds only the model's output. A long-lived desktop chat session therefore grows without limit until the provider rejects the request and the turn ends as `turn.failed` (`provider_error`). Hosts either cap history themselves or truncate the session.

That violates AxIom's positioning: a host should not have to reimplement agent plumbing, and the runtime already owns request composition (`docs/sessions-and-events.md:41-42`, `AGENTS.md` §2.4 "Iterations, History, and Persistence"). The one existing trimming hook is the Rust-only `TurnHook::before_iteration` (`crates/axiom-core/src/traits.rs:90`, run at `crates/axiom-runtime/src/turn.rs:480-490`); non-Rust hosts cannot use it, so a hook-only contract leaves C, C++, Qt, Node/Electron, and Tauri hosts on their own.

The platform constraint that shapes every option is that history is durable only for successful turns: the complete staged user/assistant/tool sequence is appended atomically through `SessionStore::append` and only then exposed (`crates/axiom-runtime/src/turn.rs:1260-1315`, `docs/sessions-and-events.md:55-57`), and a failed or cancelled turn discards its staged messages. Any trims must therefore be transparent to the stored and exported history unless the contract explicitly decides to change persistence.

## Current behavior and constraints

- **Request assembly.** `run_iteration` builds `messages = system_msgs + committed + user_frags + staged` with no size check (`crates/axiom-runtime/src/turn.rs:462-466`). The pieces are fixed at turn start (`turn.rs:284-337`) except `staged`, which starts with the user input (`turn.rs:396`) and grows with each iteration's assistant message (`turn.rs:679`) and tool results (`turn.rs:692`).
  - `system_msgs`: profile `system_prompt` (`turn.rs:330-332`), the session-level context from `Session::set_context` (`turn.rs:333-336`, `crates/axiom-runtime/src/session.rs:186-206`), then system fragments from `PromptSource` (`turn.rs:337`).
  - `committed`: a snapshot of `SessionInner::history` taken at turn start (`turn.rs:291-293`).
  - `user_frags`: user fragments from `PromptSource` (`turn.rs:304-326`), placed before the staged user input.
  - `staged`: this turn's user input plus every assistant/tool message produced so far in this turn (`turn.rs:396`, `679`, `692`).
- **Temporary fragments are ephemeral.** Session context and prompt-source fragments never enter committed history; only `staged` is appended on commit (`turn.rs:1266`, `1294`, `1310`; `docs/sessions-and-events.md:37`, `63-67`). Trimming must keep this separation: it may only alter a copy used to build one request.
- **Profile surface.** `AgentProfile` fields today are `provider_id`, `model`, `system_prompt` (default `""`), `params`, optional `tools`, `max_iterations` (16), `tool_concurrency` (1), `turn_policy` (`reject`|`fifo`); there is no token or context budget field (`crates/axiom-core/src/config.rs:339-357`, `schema/config.v1.json:3-47`). `RuntimeConfig` has no global context setting either (`config.rs:107-127`, `schema/config.v1.json:667`).
- **Output vs input.** `GenerationParams` carries `temperature`, `max_tokens`, `extra` (`crates/axiom-core/src/model.rs:383-397`); `Usage { input_tokens, output_tokens }` is cumulative per iteration and summed per turn (`model.rs:359-372`, `turn.rs:655`, `AGENTS.md` §2.4). `TurnCompletedData { reason, final_message, usage }` and `TurnCompletedReason { complete, max_iterations }` (`crates/axiom-core/src/event.rs:131-142`). Usage is reported, never enforced.
- **Hook ordering and retries.** `before_iteration` runs after the request is built, may change parameters and filter tools, and every tool must remain an exact allowed spec (`turn.rs:480-518`, `docs/tools-and-extensions.md:62-65`). Retries reuse the same `request` without rebuilding or rerunning hooks (`turn.rs:528-560`, call at `turn.rs:542`).
- **History validity.** `validate_history` (`crates/axiom-core/src/model.rs:802`) enforces: optional leading `system` messages; a `user` message starts a turn and must be followed by an `assistant` message; an assistant message with `tool_calls` must be followed immediately by exactly one `tool` message per call id (no missing, duplicate, or unpaired results); after complete results another `assistant` or a new `user` turn may follow. `Message::validate_shape` (`model.rs:279-324`) also requires a `tool` message's text to serialize a valid `ToolOutput`, and rejects stray `tool_call_id`/`tool_calls` on other roles. `initial_messages` and restored histories pass through this function (`crates/axiom-core/src/config.rs:421-424`, `docs/sessions-and-events.md:22-28`).
- **Message representation.** `Message { role, content, tool_calls, tool_call_id?, name?, anthropic_blocks? }` (`model.rs:224-235`); content is text only (`ContentPart::Text`, `model.rs:139-160`, frozen decision #3). `anthropic_blocks` carries native Anthropic blocks including signatures and must be preserved intact when present (frozen decision #4).
- **Existing bounds precedent.** Entry validation rejects oversize inputs with `invalid_argument` before any task starts: `MAX_TURN_INPUT_BYTES = 4 MiB` and `MAX_SESSION_CONTEXT_BYTES = 1 MiB` (`config.rs:428-431`, checked at `config.rs:440-451` and `session.rs:191-199`). `AGENTS.md` §2.2 fixes the entry-validation rule.
- **No tokenizer dependency.** Neither `crates/axiom-core/Cargo.toml` nor `crates/axiom-runtime/Cargo.toml` depends on a tokenizer crate; the wire protocol is text-only, so an estimator deals with text and JSON only.
- **Persistence and views.** `finish_commit` appends the staged messages through `SessionStore::append` and then extends in-memory history (`turn.rs:1260-1315`); `Session::export_messages` snapshots committed history (`session.rs:214-221`); restore validates loaded history through `validate_history` (`docs/sessions-and-events.md:156-180`).

## Requirements

1. **Bounded requests.** A request that would exceed the configured budget must never be sent to a provider. The runtime must not silently truncate a message, split a tool call from its results, or drop protected content.
2. **History validity.** Trimming committed or staged messages must never produce a committed history that fails `validate_history`. The kept committed portion must remain a valid history on its own (with any leading committed `system` messages retained).
3. **Protected content.** The profile system prompt, session context, prompt-source fragments, the current turn's user input, every message the current turn has staged, and the turn's tool specs are protected: they are never dropped or edited.
4. **Deterministic.** Given the same profile, committed history, and iteration state, the trimmed request is byte-for-byte identical; trimming depends on no clock, randomness, provider behavior, or host callback.
5. **Inert by default.** Without the new configuration, v1 behavior is unchanged (same requests, same events, same contract vectors). No schema version or ABI version bump.
6. **Cancellation-aware.** Trimming adds no await points, no I/O, and no locks held across awaits; it runs after the existing cancellation check at iteration start (`turn.rs:450-452`) and is linear in the number of messages.
7. **Works on every host surface, or is an explicit documented no-op.** The feature must be reachable from the JSON profile on every binding, or a binding must state that the field is unsupported. No host callback is required.
8. **No new dependency unless justified.** A tokenizer crate is not added in v1; the estimation rule is specified below and its limits documented.
9. **Non-destructive history.** In v1, trimming never mutates committed history, the store, or `export_messages`; it only omits a prefix from the request.
10. **Metadata-only observability.** Any trimming telemetry records counts, iteration, and estimated tokens only, never message text, tool arguments, or tool results (`AGENTS.md` §2.4 allow-list, `crates/axiom-core/src/telemetry.rs:22-46`).

## Options considered

| Option | Mechanism | Pros | Cons | Effort | Parity across hosts | History risk |
|---|---|---|---|---|---|---|
| **A.** Built-in deterministic trimming policy on `AgentProfile` | Runtime drops oldest complete committed turns when a configured input-token budget is exceeded | Deterministic and offline-testable; no provider call; works identically on every host with only a profile field; preserves all stored history; inert when omitted | Heuristic token estimate is not exact; no summarization, so very old content is lost from the prompt (still stored); single over-budget turn fails explicitly | M (validation + estimator + trim step + tests + schema) | Full (JSON profile field only) | Low (request-only) |
| **B.** Host-driven hook only | Standardize `TurnHook::before_iteration` (`core/src/traits.rs:90`, `turn.rs:485`); non-Rust hosts reach it through plan 017's host-hook bridge (`docs/design/host-hooks.md`) | Maximum flexibility (host can summarize, reorder, call its own model); no new policy in the runtime | Every host must implement its own trimming, estimates, and pairing logic — the exact reimplementation AxIom avoids; unavailable to non-Rust hosts until 017 lands; no default behavior; host bugs can corrupt keying | S (documentation only) today, M+ per host | Partial until 017 lands, then still per-host policy | Host-dependent |
| **C.** Built-in model-driven summarization / compaction | Runtime calls the model to summarize older history and injects a synthetic summary message | Keeps semantic content of old turns; smallest context | Adds a model request inside a turn (latency, cost, failure modes, prompt-injection surface, nested cancellation); non-deterministic and hard to test offline; a persisted summary mutates history and breaks `export_messages`/store/restore consistency and `validate_history` semantics; a temporary summary still needs an estimation/triggering policy | L | Full only after design of summary content and persistence | High |
| **D.** Provider-side truncation / surface errors | Do nothing; rely on provider windowing or report `turn.failed` | Zero work | Silent context loss or hard failure mid-conversation; behavior differs per provider; already the status quo that breaks long desktop sessions | — | n/a | n/a |
| **A + B hybrid (recommended)** | Option A as the default built-in policy configured on `AgentProfile`; Option B (`before_iteration`, plus 017's bridge) remains the escape hatch for hosts that need a custom policy | Ships immediate parity and safe default; hosts with special needs can override; deterministic core policy is testable | Two ways to trim need a documented precedence and a post-hook budget check | M | Full for A; custom policies follow 017 | Low |

**Recommendation: A + B hybrid, with A as the v1 deliverable and B as the existing extension point.** A is the only option that gives every host surface a correct, deterministic bound without waiting for the hook bridge or duplicating logic in C++, Qt, Node, and Tauri. C is rejected for v1 because it would either mutate persisted history (a contract change that needs an explicit `AGENTS.md` amendment and a history-representation design) or introduce a second temporary-message channel with its own failure modes; it can be designed later on top of the same budget/estimator primitives. D leaves the failure mode in place. B alone is kept as a mechanism, not as the product default.

## Recommended contract

### Configuration surface

Add one optional object to `AgentProfile` (in `crates/axiom-core/src/config.rs`, re-exported to `schema/config.v1.json`):

```json
{
  "provider_id": "openai",
  "model": "example-model",
  "context_budget": { "max_input_tokens": 64000 }
}
```

- **`context_budget`** (`Option<ContextBudget>`, `#[serde(default, skip_serializing_if = "Option::is_none")]`): absent or `null` disables trimming and leaves v1 behavior exactly unchanged. It is an object so future additive fields (for example an estimation mode or provider context window) can be added within schema version 1.
- **`ContextBudget.max_input_tokens`** (`u32`, required inside the object): the upper bound, in estimated input tokens, on the `ChatRequest.messages` plus `ChatRequest.tools` content of one request. Output tokens are bounded independently by `GenerationParams.max_tokens` (`model.rs:383-397`); the host that wants a combined window subtracts its `max_tokens` when choosing `max_input_tokens`. No separate reserve field is added: a second knob would duplicate that arithmetic and tie the runtime to provider-specific window semantics. No other fields in v1.
- **Placement: `AgentProfile`, not `RuntimeConfig`.** The context window depends on the model, which is per profile. Placing it on the profile also means subagents inherit the parent's budget automatically because the child copies the effective profile; `ProfileOverrides` is `deny_unknown_fields` and accepts only `system_prompt`, `model`, and `tools` (`config.rs:458-465`), so a subagent cannot widen its own budget. A global `RuntimeConfig` default can be added additively later if hosts ask for it.
- **Validation.** `ContextBudget` validation is called from `AgentProfile::validate` (`config.rs:371`) so it applies at `create_session` (`SessionConfig::validate`, `config.rs:421`), `restore_session`, and subagent spawn, before any turn starts:
  - `max_input_tokens == 0` → `invalid_argument` with message `profile.context_budget.max_input_tokens must be a positive integer` (same shape as `max_iterations`, `config.rs:371-380`).
  - No other constraint: any positive value is accepted; whether the protected content fits is a turn-time check (below).
  - Unknown fields inside the object are tolerated (consistent with the other config structs and `AGENTS.md` §2.2 "tolerate new fields within the same schema version").
- **Schema.** Regenerate `schema/config.v1.json` with `cargo run -p axiom-agent-core --example export_schema`; never hand-edit it. The addition is additive within schema version 1 and `abi_version = 1` (`AGENTS.md` §1.1, §2.5).

### Estimation of request size

The estimator is a pure function of the `ChatRequest` about to be sent, defined so two implementations and two test runs agree byte-for-byte:

- `tokens(text) = (utf8_bytes(text) + 2) / 3` (ceiling of bytes / 3).
- For each message: `4` overhead tokens, plus the sum of:
  - for each `ContentPart::Text`: `tokens(text)` (`model.rs:139-160`; content is text-only in v1);
  - for each `ToolCall`: `tokens(id) + tokens(name) + tokens(serde_json::to_string(arguments)) + 8` (`model.rs:195-201`; `arguments` is always a JSON object);
  - `tokens(tool_call_id)` when present;
  - when `anthropic_blocks` is present, the serialized JSON byte length of the block array passed through `tokens(...)` (`model.rs:233`).
- For each `ToolSpec`: `4 + tokens(name) + tokens(description) + tokens(serde_json::to_string(parameters))` (`model.rs:331-340`).
- The request estimate is the sum over messages plus over tools. All arithmetic saturates; the budget comparison is `estimate <= max_input_tokens`.

**Why bytes/3 and not a tokenizer.** The workspace has no tokenizer dependency and adding one (vocabulary data, provider-specific tokenizer drift, a large dependency) is not justified for a bound whose exact value is not correctness-critical. Bytes/3 deliberately overestimates English prose (roughly 4 bytes per token) and is close to CJK text (roughly 3 bytes per character, about one token per character), so it errs toward trimming slightly early.

**Accuracy limits.** The estimate is not `usage.input_tokens`: providers tokenize differently, count tool schemas and message framing differently, and may not report usage at all (`Usage` defaults to zero when unreported, `AGENTS.md` §2.4). Symbol-dense text and long tool results may be undercounted. The design does not depend on exactness: overestimation trims one turn earlier, which is safe; underestimation can still be rejected by the provider, which surfaces the existing non-retryable `provider_error` and `turn.failed` without corrupting history. Provider-reported usage from a prior iteration (`model.rs:359-372`) could later calibrate the estimate (last reported input tokens plus the estimated delta) but is deliberately not part of v1: it is provider-dependent, absent for bridges that do not report usage, and would make the request depend on provider behavior, breaking requirement 4.

**Placement in the turn loop.** Trimming and estimation run inside `run_iteration` after the base message list is built (`turn.rs:462-466`) and before `before_iteration` hooks (`turn.rs:480-490`). After hooks, the runtime re-estimates the mutated request as part of the existing revalidation block (`turn.rs:491-518`); if a hook pushes it over budget, the turn fails with `invalid_argument` and message `context_budget_exceeded` rather than sending the request (requirement 1). Hooks are expected to keep the request within budget or trim it themselves.

### Trimming and compaction rules

When `profile.context_budget` is absent, none of this runs. When it is present, the algorithm in `run_iteration` is:

1. **Partition the base list** (`turn.rs:462-466`, built as a fresh `Vec<Message>`; the source vectors are untouched):
   - **Protected**: every `system_msgs` entry (profile system prompt, session context, system fragments); any leading `Role::System` messages inside `committed` (`validate_history` only allows system at the front, `model.rs:802`); all `user_frags`; the entire `staged` vector (current turn input plus every assistant/tool message of this turn); the turn's `tool_specs`.
   - **Droppable**: the part of `committed` from the first `Role::User` message onward. Split it into **turn groups**: a group starts at a `Role::User` message and ends immediately before the next `Role::User` message (or the end of `committed`). Because committed history is always valid, each group is a whole turn: user, then zero or more (assistant with `tool_calls` + exactly one `tool` per call id), ending at an assistant message. A group never contains another `user` message and never contains a partial tool-call set.
2. **Check the protected floor.** Compute `fixed = estimate(system_msgs + leading committed systems + user_frags + staged + tool_specs)`. If `fixed > max_input_tokens`, send nothing and fail the turn with `invalid_argument`, message `context_budget_exceeded` (see Failure behavior). There is no truncation of the current input and no partial drop of tool results.
3. **Choose a contiguous suffix.** `remaining = max_input_tokens - fixed`. Walk groups from newest to oldest; add a group if `running + estimate(group) <= remaining`; on the first group that does not fit, stop and drop it and every older group. Groups are never skipped, so the kept committed turns are always a contiguous suffix — never a hole in the middle. All comparisons are inclusive (`<=`).
4. **Assemble the request messages** in the existing order with the kept suffix substituted for `committed`: `system_msgs + leading committed systems + kept groups (original order) + user_frags + staged`. Then the existing hook and revalidation steps run (`turn.rs:480-518`).
5. **Nothing is synthesized or edited.** No message is shortened, reordered, merged, or rewritten. `anthropic_blocks` travel with their message: a dropped message drops its blocks whole; a kept message keeps its blocks unchanged and in their original order (frozen decision #4). No synthetic summary or placeholder message is inserted.
6. **Tool-call/result pairs are never split.** An assistant message with `tool_calls` and all of its `tool` results always live in the same turn group, so keeping or dropping the group keeps or drops the call and its results together. A group that does not fit the remaining budget is dropped whole, including the tool results; the runtime never keeps a tool result without its call or a call without all results.
7. **The current turn is protected, not trimmed.** If the staged turn itself (plus protected content and tools) exceeds the budget — for example a long tool loop in one turn — the turn fails explicitly with `context_budget_exceeded` instead of silently dropping earlier iterations' tool results (which would also leave a call without its result).
8. **Once per iteration.** Trimming runs once per `run_iteration` call, before the retry loop. Retries reuse the same request (`turn.rs:528-560`), so no retry re-trims or rebuilds history; committed history does not change during a turn.
9. **Cost and cancellation.** The estimator and the group walk are synchronous, allocation-light (text byte lengths and per-call/per-tool JSON), linear in the number of committed messages, and contain no await, I/O, or lock. The existing cancellation check at the start of `run_iteration` (`turn.rs:450-452`) runs first; a cancellation during a provider attempt, retry sleep, or tool phase follows the existing paths, and trimming never happens for an aborted turn.

### History invariants and tool-call pairing

**Decision: committed history is never mutated by trimming in v1.** The full history stays in `SessionInner::history`, in the `SessionStore`, in `export_messages`, and in later `restore_session` views. Trimming only omits a prefix from the `ChatRequest` of one iteration. On success, `finish_commit` appends the complete staged turn (`turn.rs:1260-1315`) regardless of what was trimmed, so the store, `Session::export_messages` (`session.rs:214-221`), and restored sessions (`docs/sessions-and-events.md:156-180`) remain identical to untrimmed runs. There is no prefix removal from storage and no synthetic summary message in v1.

The invariant to assert and test is: for any valid committed history `H = L + G1 + ... + Gn` (where `L` is leading `system` messages and `Gi` are turn groups), for every `k` in `0..=n`, the concatenation `L + G(k+1) + ... + Gn` is accepted by `validate_history` (`model.rs:802`). This holds because `L + G1 + ... + Gn` is valid, each `Gi` begins with a `user` message, and `validate_history`'s state machine returns to the same state at each turn boundary; removing a prefix of whole groups starts the machine at the same `Start` state followed by the same suffix, and the end state is unchanged. Consequently the kept committed portion is valid on its own. The trimmed request as a whole is not passed through `validate_history` today (the full request already places `user_frags` before the staged user input, so the assembled request is not a validated history); the invariant applies to the committed portion, which is what the store and export promise.

Tool-call/result pairing is protected by the group boundary: a `tool` message cannot begin a group (groups begin with `user`), and every assistant `tool_calls` message and its results are inside one group. A history that is valid under `validate_history` therefore cannot be cut between a call and its results by this algorithm.

If a future contract wants true compaction (rewriting history, persisting a summary, or a summary message), it needs its own design and an explicit `AGENTS.md` amendment: either the summary is temporary and injected like session context (never persisted, not in `export_messages`) or it is persisted, which changes `SessionStore` contents, `export_messages`, `restore_session`, and the meaning of `initial_messages` and requires a history-representation decision. The design does not hand-wave that into v1.

### Observability and events

- **No new event type, envelope, or schema version.** The event contract in `schema/events.v1.json` and `AGENTS.md` §2.3 is unchanged. Bridge hosts still receive the trimmed request in `provider.request` (`crates/axiom-core/src/event.rs:114-119`), which is the request actually sent.
- **Structured log record.** When trimming changed anything (at least one group dropped), emit one structured record through the existing `RuntimeInner::log` path (`crates/axiom-runtime/src/runtime.rs:118-127`) regardless of `diagnostics`, target `axiom.context_budget`, message `history trimmed`, level `info`. Only metadata fields, all on the allow-list (`crates/axiom-core/src/telemetry.rs:22-46`): `session_id`, `turn_id`, `iteration`, `input_tokens` (the estimated input tokens of the trimmed request), plus two new additive allow-list fields `dropped_messages` and `budget_tokens` (see below). Never message content, tool arguments/results, or signatures.
- **Session `diagnostic` event.** Following the existing provider-retry pattern (`turn.rs:573-599`, `DiagnosticData` at `event.rs:215-221`), when `RuntimeConfig.diagnostics = true` emit one `diagnostic` event per trimmed iteration into the session stream: level `info`, target `axiom.context_budget`, message `history trimmed`, fields limited to the same metadata numbers plus `session_id`/`turn_id`/`iteration`. It is emitted before the provider attempt for that iteration and does not recursively emit diagnostics (`AGENTS.md` §2.4). Because `ProviderRequest` ordering relative to `iteration.started` is fixed in contract vectors, the event appears only when diagnostics is enabled (default false), so no existing vector changes.
- **Allow-list amendment.** Add `dropped_messages` and `budget_tokens` to `ALLOWED_FIELDS` (`crates/axiom-core/src/telemetry.rs:22-46`) and to the field mapping in `docs/observability.md`. Both are counts, not content, and are additive. (Alternative: reuse `input_tokens` only and omit counts; rejected because operators diagnosing trimming need the dropped count and budget.)
- **No content in telemetry** (`AGENTS.md` §2.4: IDs, iteration, provider_id, model, attempt, duration, usage, status, error_code only plus the two new counts).

### Failure behavior

| Condition | Detected at | Error code | Message | Turn outcome |
|---|---|---|---|---|
| `context_budget.max_input_tokens == 0` | `AgentProfile::validate` at session create/restore/subagent spawn | `invalid_argument` | `profile.context_budget.max_input_tokens must be a positive integer` | No session/turn starts (entry validation, `AGENTS.md` §2.2) |
| `context_budget` is not an object or `max_input_tokens` is missing/non-integer | JSON deserialization of `SessionConfig`/`AgentProfile` | `invalid_argument` | JSON schema/parse error | Creation rejected before any task |
| Protected content + tools exceed `max_input_tokens` | `run_iteration` step 2 before any provider attempt | `invalid_argument` | `context_budget_exceeded` | `turn.failed`; no request sent; staged turn discarded; committed history unchanged |
| A `before_iteration` hook grows the request beyond budget | post-hook re-estimation, `turn.rs:491-518` | `invalid_argument` | `context_budget_exceeded` | `turn.failed`; no request sent; staged discarded |
| A single committed group does not fit but older content does | trimming step 3 | none | none | Group dropped whole; request still within budget; no error |
| Estimator underestimates and the provider rejects for length | provider response/stream | `provider_error` (existing, non-retryable) | provider message as today | `turn.failed`; unchanged v1 behavior; no automatic re-trim-and-retry |
| Turn cancelled before or during the request | existing cancellation checks (`turn.rs:450-452`, retry loop) | `cancelled` | — | single `turn.cancelled`; staged discarded; no trimming event pending |
| `context_budget` absent | — | none | — | v1 behavior byte-for-byte unchanged |

`invalid_argument` with the stable message `context_budget_exceeded` follows the existing pattern of stable named failure messages such as `subagent_depth_limit` / `subagent_concurrency_limit` (`docs/tools-and-extensions.md:131-165`) and avoids adding a new error code to the frozen mapping (`AGENTS.md` §2.2).

## Binding and ABI implications

- **No new ABI function, no header change, no version bump.** The field travels inside the `SessionConfig` / `AgentProfile` JSON that every surface already accepts:
  - C ABI: `axiom_session_create(runtime, session_config_json, out_session_id)` parses `SessionConfig` (`crates/axiom-capi/ABI.md:19`, `crates/axiom-capi/src/lib.rs:116-133`); no new export, `include/axiom/axiom.h` unchanged.
  - Node/Electron: `AgentProfile` in `bindings/axiom-napi/ts/types.ts:63-72` gains optional `context_budget?: { max_input_tokens: number }`; the config is passed to Rust as-is.
  - Tauri: `axiom_create` takes `config: SessionConfig` (`crates/axiom-tauri/src/commands.rs:17`); JSON passes through.
  - Qt/C++: `SessionConfig` JSON is forwarded unchanged; no C++ API addition is required.
  - Rust: the field is on `axiom_core::config::AgentProfile`; subagent children inherit it; `ProfileOverrides` cannot change it (`config.rs:458-465`).
- **Existing error codes only.** `context_budget_exceeded` is an `invalid_argument` message, so every binding's existing error mapping already carries it.
- **Frozen contract wording to amend (proposal; do not edit `AGENTS.md` here):**
  - §2.3 `AgentProfile` defaults row: `{provider_id, model, system_prompt: "", params: {}, tools?: string[], max_iterations: 16, tool_concurrency: 1, turn_policy: "reject", context_budget?: {max_input_tokens: u32}}`; omitted `context_budget` disables trimming.
  - §2.4 "Iterations, History, and Persistence": add a bullet: when `AgentProfile.context_budget` is set, each request is built with the oldest complete committed turns omitted so that the estimated input size does not exceed `max_input_tokens`; protected messages (system prompt, session context, prompt-source fragments, current turn input and staged messages, tools) and tool-call/result groups are never split; committed history, the store, and exports are unchanged; a request whose protected content exceeds the budget fails the turn with `invalid_argument` (`context_budget_exceeded`) without sending it.
  - §2.4 "Structured Observability": add `dropped_messages` and `budget_tokens` to the allowed field list.
  - `docs/sessions-and-events.md` `AgentProfile` table (lines 9-19) and the "Each request is built..." bullet (lines 41-42); `docs/tools-and-extensions.md` `before_iteration` note (lines 62-65) to state the post-hook budget re-check; `docs/observability.md` allow-list mapping.
- **Option B surfaces.** Rust hosts keep using `TurnHook::before_iteration` (`core/src/traits.rs:90`); non-Rust hosts will use the host-hook bridge designed by plan 017 (`docs/design/host-hooks.md`) once implemented. A host hook runs after the built-in trim and must keep the request within the budget; a host wanting a different policy (for example summarization as a temporary system fragment) implements it in the hook and may leave `context_budget` unset.

## Test strategy

No executable tests are added by this design spike. The follow-up implementation plan should add tests at these concrete locations, each asserting the named invariant:

**`crates/axiom-runtime/tests/context_budget.rs` (new), using the scripted bridge fixtures from `tests/support`:**
- `trims_oldest_complete_turns_deterministically` — session with three committed turns and a budget that fits only the newest; assert the first `provider.request` message list equals `[user_frags?, system..., kept suffix..., staged user input]` exactly, and assert two runs produce identical request JSON (requirement 4).
- `never_splits_tool_call_from_result` — committed history contains a turn `user → assistant(tool_calls: call_1, call_2) → tool(call_1) → tool(call_2) → assistant`. With a budget that forces that turn out, assert the request contains no message whose `tool_call_id` is `call_1`/`call_2` and no assistant message with those `tool_calls`; with a budget that keeps it, assert all four messages appear in order with both results. Invariant: tool-call groups are kept or dropped whole (`validate_history` state machine).
- `keeps_system_context_and_prompt_fragments` — enable `set_context` (`session.rs:186-206`) and a `PromptSource`; set a tight budget; assert profile prompt, session context message, system fragments, and user fragments are all present in every request. Invariant: requirement 3 protected set.
- `keeps_current_turn_staged_messages_across_iterations` — a multi-iteration tool turn whose staged messages are large; assert all prior staged assistant/tool messages appear in the second request even though committed history was trimmed. Invariant: requirement 3 and rule 7.
- `leading_system_messages_are_preserved` — `initial_messages` starting with a `system` message plus turns; assert the leading system message stays and only whole user-initiated groups are dropped. Invariant: kept committed portion passes `validate_history`.
- `protected_content_over_budget_fails_without_request` — budget below the protected floor; assert `turn.failed` with `error.code == "invalid_argument"` and `error.message == "context_budget_exceeded"`, zero provider requests on the scripted bridge, `export_messages()` unchanged, and subsequent turns on the same session still work. Invariant: requirement 1 and no partial history.
- `trimming_does_not_mutate_history` — after a trimmed turn completes, assert `export_messages()` equals the full untrimmed committed sequence (all turns, user/assistant/tool) and, with a `SessionStore` test double (see `crates/axiom-runtime/tests/store.rs`), that `append` received the complete staged turn. Invariant: history invariants decision (no mutation).
- `retries_reuse_the_trimmed_request` — scripted provider returns a retryable error once then succeeds; assert the two `provider.request` payloads carry identical `messages` and that trimming/hook logic did not run twice (a counting hook sees one `before_iteration` call per iteration, not per attempt). Invariant: retry-reuse rule (`turn.rs:528-560`).
- `trimming_is_absent_without_budget` — no `context_budget`; assert the request equals the pre-change expectation, no `diagnostic` event appears, and existing `tests/contracts/*.json` scenarios are unaffected. Invariant: requirement 5 (inert default).
- `diagnostic_event_only_when_diagnostics_enabled` — same trimmed turn under `diagnostics = false` and `true`; assert the `diagnostic` event (`target = "axiom.context_budget"`, level `info`) appears only in the second, and that its `fields` contain no message text, tool arguments, or tool results. Invariant: metadata-only observability.
- `budget_is_inherited_and_not_overridable_by_subagents` — child spawned through `axiom_spawn_subagent` inherits the parent's budget; a `profile_overrides` payload containing `context_budget` is rejected (`deny_unknown_fields`). Invariant: subagent profile rules.

**`crates/axiom-runtime/tests/extensions.rs`:**
- `hook_cannot_exceed_context_budget` — a `before_iteration` hook that injects an extra message pushes the estimate over budget; assert `turn.failed` with `invalid_argument` / `context_budget_exceeded` and no provider request. A hook that only filters tools keeps the request valid and within budget.
- `hook_receives_already_trimmed_request` — assert the hook's `ChatRequest` messages are the trimmed list (built-in trimming precedes hooks).

**`crates/axiom-core/tests/contracts.rs`:**
- Schema/round-trip: `AgentProfile` deserializes without `context_budget` (field is `None`, serialization omits it), deserializes with `{"context_budget":{"max_input_tokens":128}}`, and `AgentProfile::validate` rejects `max_input_tokens: 0` with `invalid_argument`; `SessionConfig` with invalid budget is rejected before session creation. `cargo run -p axiom-agent-core --example export_schema -- --check` covers the committed `schema/config.v1.json`.

**`crates/axiom-runtime/tests/sessions.rs` and `store.rs`:**
- `restore_session_validates_context_budget` — restoring with `max_input_tokens: 0` returns `invalid_argument` and exposes no session.
- `restored_session_trims_without_rewriting_store` — restore a long history and run a trimmed turn; assert the stored/exported history still contains every original turn plus the new staged turn.

**`crates/axiom-runtime/tests/telemetry.rs`:**
- Assert `diagnostic` event and log record fields for a trimmed turn are on the allow-list after adding `dropped_messages` and `budget_tokens`, and that no content-bearing field is recorded.

**Contract vectors and parity (`tests/contracts/*.json`, `scripts/parity.mjs`):**
- Existing vectors must remain unchanged because `context_budget` is omitted in all of them (default-off requirement 5); `node scripts/parity.mjs` must pass without edits. A dedicated budget vector is not added in v1: it would require updating the Rust, Node, and C++ runners and all three normalized expectations for a feature whose default is off, and the runtime tests above cover the semantics. If maintainers want cross-language proof, add one later with the same profile field in all three runners.

## Open questions for maintainer sign-off

1. **Estimation method.** Use the bytes/3 heuristic above, add a tokenizer dependency, or calibrate from provider-reported `usage.input_tokens`? *Recommended: bytes/3 heuristic in v1 (deterministic, no dependency, safe overestimate for English); consider usage calibration in a later additive step.*
2. **Default off or default on.** Should `context_budget` be omitted = no limit (v1-preserving), or should a default budget apply to every profile? *Recommended: omitted = disabled in v1; a default-on value would change behavior for existing sessions and needs a deliberate versioned decision.*
3. **Does compaction ever rewrite history?** Does v1 only omit a request prefix, or do we want persisted summaries/prefix removal? *Recommended: request-only in v1; any rewrite needs a separate design, `AGENTS.md` §2.4 amendment, and decisions for `SessionStore`, `export_messages`, `restore_session`, and `initial_messages`.*
4. **Error code for over-budget protected content.** Existing `invalid_argument` with stable message `context_budget_exceeded`, or a new error code? *Recommended: existing code plus named message (precedent: `subagent_depth_limit`), avoiding a new ABI code in v1.*
5. **Event and diagnostic surface.** Emit a `diagnostic` event only under `diagnostics = true` plus a structured log record always, and extend the allow-list with `dropped_messages` and `budget_tokens`? *Recommended: yes; no new event type; never include content.*
6. **Post-hook over-budget behavior.** Fail the turn with `context_budget_exceeded`, ignore the budget after hooks, or re-trim after hooks? *Recommended: fail the turn (requirement 1); hooks are trusted but must respect the profile budget.*
7. **Field shape and placement.** `AgentProfile.context_budget.max_input_tokens` object, a flat `AgentProfile.max_input_tokens`, or a `RuntimeConfig` default plus per-profile override? *Recommended: the object on `AgentProfile` only in v1; a `RuntimeConfig` default and per-profile override can be added additively later.*
8. **Automatic re-trim-and-retry on provider length errors.** If the estimate undercounts and a provider rejects for length, should the runtime shrink the request and retry? *Recommended: no in v1; a context-length rejection is a non-retryable `provider_error` (frozen decision #9 retry classes), and retrying with a different request would complicate the retry contract and determinism.*
