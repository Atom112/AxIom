# Design: multimodal input for wire schema v2

> Status: proposal (spike output). Delete this file after the implementation
> described here lands (AGENTS.md §6).

## Problem and positioning

Desktop agent hosts routinely need to hand the model images: a screenshot the
user just captured, a file dragged onto the window, or an image pasted from the
clipboard. AxIom's positioning is that hosts do not reimplement agent plumbing
(history, turns, tool loops, retries, events). Today that promise stops at the
image boundary:

- **OCR / text conversion in the host** loses layout and visual detail,
  duplicates a preprocessing stack in every host (Node, Tauri, Qt, C++), and
  the converted text cannot be validated, audited, or later re-attached to the
  message the model actually saw.
- **Provider-bridge hacks** can smuggle provider-specific image payloads
  through a custom bridge provider, but the runtime never sees them: committed
  history, `export_messages`, `initial_messages`, and events stay text-only, so
  a restored session cannot reproduce the conversation and the C ABI / bindings
  cannot express the request at all.
- A host that wants both a native built-in provider and image input today must
  choose between the two.

This document defines a v2 wire contract for **image input** (inline image
parts carried by user messages and turn input) that keeps text-only hosts and
providers working unchanged, validates everything at entry, bounds memory, and
maps cleanly to both built-in providers. Document/file attachments and model
image *output* are explicitly out of scope for v2 (see open questions).

## Current constraints (v1 frozen contract)

- **Frozen decision #3** (`AGENTS.md:56`): content accepts only
  `{"type":"text","text":"…"}`; the schema uses a non-matchable `image:false`
  placeholder in `$defs`; image input is not exposed.
- `crates/axiom-core/src/model.rs:137-141`: `ContentPart` is a tagged enum with
  a single `Text { text: String }` variant (`#serde(tag = "type",
  rename_all = "snake_case")`). `ImageContentPart` (`model.rs:156-166`) emits
  the literal schema `false`, referenced from `ContentPart`'s `oneOf`
  (`model.rs:168-187`).
- `schema/config.v1.json:110-132` (`ContentPart`) has a `oneOf` of the text
  object and `{"$ref":"#/$defs/image"}`; `schema/config.v1.json:616` is
  `"image": false`. `Message` (`schema/config.v1.json:183`) has
  `content: [ContentPart]`; `TurnInput` (`schema/config.v1.json:576`) is
  `{text: string}` only.
- `Message` is shared by every surface: committed session history and
  `SessionConfig.initial_messages` / `export_messages`, events
  `message.completed` (`crates/axiom-core/src/event.rs:46-49`) and
  `turn.completed` (`event.rs:137-142`), the provider-bridge `ChatRequest`
  (`AGENTS.md:96`, `schema/config.v1.json:80`), and every binding's JSON
  envelope (`bindings/axiom-napi/ts/types.ts:49-56,73`;
  `crates/axiom-tauri/src/commands.rs:113`).
- Validation lives in core and is reused by all layers:
  `Message::validate_shape` (`model.rs:279-333`), `validate_history`
  (`model.rs:802-926`), `SessionConfig::validate` (`config.rs:419-425`),
  `TurnInput::validate` (`config.rs:439-458`). Existing size bounds follow the
  `MAX_*_BYTES` convention (`MAX_TURN_INPUT_BYTES`, `MAX_SESSION_CONTEXT_BYTES`
  in `config.rs:427-431`).
- Provider request builders read `msg.text()` only:
  `openai_message` (`crates/axiom-providers/src/openai.rs:102-140`) emits
  string `content`; the Anthropic builder (`anthropic.rs:66-115`) builds a
  single `{"type":"text","text":…}` block per user message and lifts system
  text to top level (`anthropic.rs:120`). `preserve_thinking` re-sends
  stored `anthropic_blocks` unchanged (`anthropic.rs:88-95`) and
  `rebuild_assistant_blocks` (`anthropic.rs:148-163`) rebuilds assistant
  blocks; adjacent same-role blocks merge (`anthropic.rs:165-173`).
- Event envelope `schema_version` is `1` (`event.rs:268-292`, checked on
  deserialize at `event.rs:340-348`); wire/ABI compatibility rules are
  `AGENTS.md:207` and `crates/axiom-capi/ABI.md:79-80` (additive JSON fields
  are compatible; breaking wire changes bump `schema_version`; ABI signature
  changes bump `abi_version`).
- This is therefore a **v2-only change**. It cannot be made additive in v1
  because `ContentPart` is a closed `oneOf`/tagged enum whose image branch is
  the deliberately unmatchable `false` placeholder, and `tests/contracts.rs`
  pins that (`crates/axiom-core/tests/contracts.rs:494-503` rejects
  `{"type":"image",...}`; `contracts.rs:784` asserts
  `events_schema["$defs"]["image"] == false`).

## Requirements

1. **Text-only hosts and providers keep working unchanged when no non-text part
   is present.** `{"type":"text","text":"…"}` parts, `TurnInput {"text":…}`,
   `initial_messages`, and text-only provider request bodies remain valid and
   byte-identical to v1 output (existing fixtures unchanged).
2. **Exact validation at entry.** Malformed base64, unknown/unsupported media
   types, size or count violations, unknown fields, and image parts in
   disallowed roles return `invalid_argument` before a task starts
   (`AGENTS.md` §2.2).
3. **Bounded memory and size.** Every accepted image is bounded per part, per
   message, per turn, and in imported history by compile-time constants; a
   rejected oversized payload must not be decoded/allocated before rejection.
4. **No secrets or content in logs, diagnostics, errors, or telemetry.**
   Image bytes (and any future URLs) never appear in error messages, tracing
   fields, `diagnostic` events, or the log sink (`AGENTS.md:318`, §4.4).
5. **Provider-capable degradation, never silent loss.** If the selected
   provider, model, or bridge cannot accept an image, the request fails
   explicitly (`provider_error` from a built-in provider, or a bridge
   completion error); the runtime never strips an image part and continues.
6. **Tool results carry text/JSON only in v2.** Tool messages must serialize a
   `ToolOutput` whose `result` is JSON (`model.rs:318-330`,
   `turn.rs:1110-1125`); images are not allowed in tool messages. Rationale:
   `ToolOutput` is also flattened into `tool.completed` events and the tool
   loop's backfill contract, and hosts/tools that need an image can return a
   description or reference instead. Allowing tool-result images is a
   separate protocol change (open question 2).
7. **Runtime performs no network fetch.** The runtime never retrieves a URL
   or dereferences a file path on behalf of an image part; it only validates
   and forwards content.
8. **Versioned wire contract.** The change lands as schema v2 with new
   generated schema files; v1 schema files remain frozen for reference.
9. **Deterministic, offline-testable.** All new behavior is covered by local
   fixtures and contract vectors with no real network or keys (§4.4).

## Options considered

| Option | What it is | Trade-offs | Security implications |
|---|---|---|---|
| **A. Image by URL only** | `{"type":"image","source":{"kind":"url","url":"https://…"}}`; host hosts the asset; runtime passes the URL through to the provider. | Small messages and history, no base64 memory cost. But local desktop assets (screenshots, clipboard, temp files) have no URL; hosts must run a local HTTP server or upload to public storage; remote providers must be able to reach the URL; signed URLs expire; tests need a server; proxies may rewrite. | If the runtime ever fetched the URL: **SSRF** (internal metadata, loopback, file schemes) and local network probing. Even pass-through leaks an asset URL and access token to the provider; if a model/provider later re-fetches it, access control is provider-side. Redaction must also cover URLs (which often embed tokens). |
| **B. Inline base64 data + MIME (+ optional URL)** | `{"type":"image","source":{"kind":"base64","media_type":"image/png","data":"…"}}`; optionally a `url` source kind. | Self-contained: works for screenshots, clipboard, dragged local files, offline tests, and session restore. Cost: base64 expands ~4/3, memory copies in history/export/bridge JSON, larger `provider.request` payloads. | No SSRF because the runtime never fetches. Memory amplification is the main risk → bounded by constants and size-checked before decode. Base64 is part of history/export/events so it must be redacted from logs (it is opaque content). If a URL kind is later added, it must remain pass-through-only and documented as host-fetched. |
| **C. Files/documents handled outside the runtime via tool results only** | Host exposes an "attach file" tool; model calls it; tool returns text/JSON (e.g. OCR text or a summary). Keeps v1 schema untouched. | No schema change, but every host reimplements extraction; screenshots/clipboard do not fit a tool-call shape; the image is not part of the user turn so ordering/attachment semantics are lost; the model must call a tool before it can see the file; session export cannot reproduce what the model saw. Fails requirement "hosts do not reimplement agent plumbing". | Host-side file access risk is entirely in the host; runtime unchanged. Still needs output redaction if tool results embed file content. |
| **D. Opaque provider-native blocks in messages** (mirroring `anthropic_blocks`) | `{"type":"native","blocks":[…]}` or expose `anthropic_blocks` as a general input field. | Maximum provider fidelity, but leaks a provider dialect into the core wire contract; every binding, bridge host, and store must understand opaque provider JSON; no cross-provider mapping; arbitrary size/structure defeats bounded validation; conflicts with frozen decision #4 (`anthropic_blocks` is internal-only, `AGENTS.md:57`, `AGENTS.md:96`) and `AnthropicBlocks` is excluded from the bridge. | Treating attacker-controlled opaque blocks as provider JSON is a validation/memory hole; signatures and thinking blocks must never be replayed across providers; redaction boundary becomes unclear. |

**Recommendation: Option B, base64-only in v2.** Include exactly one new
`ContentPart` variant: `image` backed by inline base64 with a MIME type, plus
an optional `detail` hint. Do **not** include a `url` source kind in v2; a URL
kind can be added later as a new `source.kind` value (additive within a
contract that already accepts images) if a host need appears, with a documented
pass-through-only, no-runtime-fetch policy. Tool-result files stay Option C
(outside the runtime) in v2.

## Recommended wire shape (v2)

### ContentPart variants

`ContentPart` becomes a closed tagged union (`type` is the tag;
`additionalProperties: false` on every variant; `snake_case` fields):

```json
{"type":"text","text":"…"}
```

(unchanged, byte-for-byte compatible with v1; the `$defs.image: false`
placeholder is replaced by the real `image` definition).

```json
{
  "type": "image",
  "source": {
    "kind": "base64",
    "media_type": "image/png",
    "data": "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg=="
  },
  "detail": "auto"
}
```

- `type`: `"image"`.
- `source.kind`: `"base64"` in v2 (any other value, including `"url"`, is a
  validation error `invalid_argument`). Closed object, `additionalProperties:
  false`. `source.media_type` is one of `image/png`, `image/jpeg`,
  `image/webp`, `image/gif`; `source.data` is standard base64 (RFC 4648
  alphabet, `=` padding, no whitespace, no data URI prefix).
- `detail`: optional; one of `"low" | "high" | "auto"`. Absent means
  provider default. It is a rendering hint, not content: OpenAI forwards it;
  Anthropic has no equivalent field and ignores it (documented, not a silent
  content drop). Unknown fields anywhere in the variant are rejected.
- `additionalProperties: false` on image source and top-level part; `required`
  is `["type","source"]` (and `["type","text"]` for text).
- In Rust this is `ContentPart::Image { source: ImageSource, detail:
  Option<ImageDetail> }` with `ImageSource::Base64 { media_type: String,
  data: String }`, both with `#[serde(deny_unknown_fields)]` and explicit
  hand-written `JsonSchema` (replacing `ImageContentPart` at `model.rs:156-187`).
- `TurnInput` keeps `text` and gains an optional `images` array:
  `{"text":"…","images":[{"type":"image","source":{…}}]}`. Each `images`
  entry is the same image `ContentPart` object. `text` may be empty **only
  when `images` is non-empty**; a turn with blank text and no images is still
  rejected. The runtime builds the user message as text part (if non-empty)
  followed by the image parts in order. Text-only `{"text":"…"}` input is
  unchanged.

### Size, count, and MIME limits

All limits are compile-time constants in `crates/axiom-core/src/config.rs`
next to `MAX_TURN_INPUT_BYTES` (`config.rs:427-431`); they are **not**
configurable in v2 (no new config fields, no schema config surface; matches
`TurnInput` which is likewise fixed).

| Constant | Value | Applies to |
|---|---|---|
| `MAX_IMAGE_BYTES` | `5 * 1024 * 1024` (5 MiB) decoded | each image part (`data` decoded length) |
| `MAX_IMAGES_PER_MESSAGE` | `8` | image parts in one `Message` (and in one `TurnInput.images`) |
| `MAX_MESSAGE_IMAGE_BYTES` | `20 * 1024 * 1024` (20 MiB) decoded | decoded image bytes in one `Message` |
| `MAX_TURN_IMAGE_BYTES` | `20 * 1024 * 1024` (20 MiB) decoded | decoded image bytes accepted in one `TurnInput` |
| `MAX_HISTORY_IMAGE_BYTES` | `64 * 1024 * 1024` (64 MiB) decoded | total decoded image bytes across `SessionConfig.initial_messages` (checked in `SessionConfig::validate`, `config.rs:419-425`, and on store restore) |

Decoded length is derived arithmetically from the base64 length (and the
padding count) **before** any decode; validation scans the base64 alphabet and
padding without allocating a decoded buffer. The runtime never needs to decode
— both providers accept the base64 string directly — so no decoded copy exists
in core at all. `media_type` is the allow-list above (PNG, JPEG, WebP, GIF);
everything else is rejected. Violations report `invalid_argument` with a
constant message that includes only the limit name or the offending field path
(e.g. `"image part exceeds MAX_IMAGE_BYTES"`, `"unsupported image media_type"`,
`"image data is not valid base64"`); no payload fragments are echoed.

### History and validation rules

- **`validate_shape` / content validation** (`model.rs:279-333`, extended with
  a `validate_content(role)` helper called for every message):
  - `system`: text only; an image part is `invalid_argument` (both built-ins
    serialize system as a plain string: `openai.rs:104`,
    `anthropic.rs:77-81,120`).
  - `user`: text and/or image parts, in order; at least one meaningful part
    (non-empty text or a valid image); each image validated per the limits
    above; image count/bytes per message enforced.
  - `assistant`: text and `tool_calls` only; images rejected (v2 has no model
    image output; stream chunks carry only text/reasoning/tool-call deltas,
    `AGENTS.md:96`, `model.rs:423-575`).
  - `tool`: exactly one text part that parses as `ToolOutput`
    (`model.rs:318-330`); images rejected (requirement 6).
- **`validate_history`** (`model.rs:802-926`): the empty-content checks at
  `model.rs:811-826` become "user message must contain text or image",
  "assistant message must contain text or tool calls" (images already
  rejected for assistant), "system message must contain text". Role-order and
  tool-call pairing rules are unchanged. Image parts do not affect pairing;
  adjacent user turns are still forbidden by the state machine.
- **`initial_messages`**: goes through `validate_history` already
  (`config.rs:419-425`), so it automatically inherits the role rules; add the
  `MAX_HISTORY_IMAGE_BYTES` total check. Restore (`restore_session`) uses the
  same validation path (`AGENTS.md` §2.4) so a stored v1 history restores
  unchanged (text only) and a v2 history validates identically.
- **`export_messages`**: returns the stored content **verbatim**, including
  inline base64, without rewriting or stripping. A host that persists exports
  handles the size/privacy itself; the runtime does not downsample or drop
  images on export (silent loss is forbidden). `Message.content` order is
  preserved.
- **Turn assembly**: `turn.rs:396` currently stages
  `Message::user(req.input.text.clone())`; v2 stages text + image parts from
  `TurnInput`. Assistant messages built from the assembler (`turn.rs:659-677`)
  remain text-only; tool messages (`turn.rs:1110-1125`) remain serialized
  `ToolOutput` text.

### Events and bridge protocol

- **Events carry no image bytes in v2.** The only event payloads containing a
  full message are `message.completed` (`event.rs:46-49`) and
  `turn.completed.final_message` (`event.rs:137-142`); both are **assistant**
  messages, which cannot contain images (above). User messages — the only
  place images appear — are never emitted in events. So large inline payloads
  do not enter the session event buffer and backpressure/capacity semantics
  (`event_bus.rs:274`, capacity from `event_capacity`, `AGENTS.md:106`) are
  unchanged.
- **`provider.request` (bridge) does carry the image payload.** It embeds the
  full `ChatRequest` (`AGENTS.md:96`, `event.rs` variant table), so a bridge
  caller receives the base64 in the event JSON and must translate it for its
  upstream. This is one event per attempt, bounded by the limits; the bridge
  channel capacity is counted in blocks, not bytes (`bridge.rs:29-34`,
  `AGENTS.md:184`), so a 20 MiB request counts as one block while production
  is backpressured normally. Document that hosts should consume provider
  requests promptly; worst-case retained bytes in an unread session queue are
  `event_capacity × largest provider.request` in theory, though a session has
  at most one active turn (`turn_policy = "reject"`, `AGENTS.md:106`) and the
  runtime pauses the producer once the event queue is full. A future
  byte-aware queue bound is out of scope here.
- **Bridge response side: no new `StreamChunk` type.** Provider responses
  remain `text_delta`/`reasoning_delta`/`tool_call_delta`/`usage`/`finish`
  (`AGENTS.md:96`, `model.rs:423-575`); `AnthropicBlocks` stays internal and
  non-emittable (`bridge.rs:53-68`). The bridge host only needs to accept the
  new parts in `ChatRequest.messages` and map or reject them.
- **Event `schema_version` becomes 2.** `events.v1.json` embeds `Message`
  (via `message.completed`/`turn.completed`), whose `$defs.ContentPart`
  changes, so the event schema is not v1-compatible. Set
  `SCHEMA_VERSION = 2` (`AGENTS.md:11`); `Event` emits `schema_version: 2` and
  rejects other versions on deserialize (`event.rs:340-348`). A consumer
  speaking v1 must be updated to accept envelope version 2 (see migration).

### Provider mappings

**OpenAI-compatible** (`openai_message`, `openai.rs:102-140`):

- User message with only text parts: unchanged — `{"role":"user","content":
  "<concatenated text>"}` (string, not array), so text-only bodies stay
  byte-identical.
- User message containing at least one image part: `content` becomes an array
  preserving the `ContentPart` order:
  ```json
  {"role":"user","content":[
    {"type":"text","text":"describe this"},
    {"type":"image_url","image_url":{"url":"data:image/png;base64,<data>","detail":"auto"}}
  ]}
  ```
  `detail` is included only when the part carried it. Text parts emit
  `{"type":"text","text":…}`; image parts emit an `image_url` object with a
  data URI built from `media_type` and `data` (no re-encoding).
- System, assistant, and tool messages are unchanged (`openai.rs:104-138`).
- `params.extra` still cannot override `messages` (`RESERVED_EXTRA`,
  `openai.rs:65`); no image behavior is reachable via `extra`.

**Anthropic Messages** (`anthropic.rs:66-115`):

- System stays lifted to the top-level string (`anthropic.rs:120`) and is
  text-only.
- User message: content blocks are built from parts in order:
  - text part → `{"type":"text","text":"…"}`
  - image part → `{"type":"image","source":{"type":"base64","media_type":"<media_type>","data":"<data>"}}`
  - `detail` is not sent (Anthropic has no equivalent).
  - A text-only user message produces the same single text block as today
    (`anthropic.rs:84`), preserving existing fixture expectations.
  - Adjacent same-role blocks still merge via `push_blocks`
    (`anthropic.rs:165-173`), so a user text+image message followed by a tool
    result merges as before.
- Assistant: `preserve_thinking=true` re-sends stored `anthropic_blocks`
  unchanged when present (`anthropic.rs:88-95`); otherwise
  `rebuild_assistant_blocks` (`anthropic.rs:148-163`) builds text/tool_use only.
  Assistant messages cannot contain image parts, so preserved blocks never
  need to be merged with image input; user images are always rebuilt from
  `ContentPart`. Preserved blocks remain internal (frozen decision #4,
  `AGENTS.md:57`) and are never synthesized from image parts.
- Tool messages: `tool_result` blocks unchanged (`anthropic.rs:100-111`).

**Unsupported providers/models**: there is no model capability registry in
v2 (arbitrary OpenAI-compatible gateways have no portable capability
declaration; `ProviderConfig` has no capability field, `AGENTS.md:107`).
A built-in provider sends the mapped request; if the upstream rejects it, the
HTTP error surfaces as `provider_error` (`AGENTS.md` §2.2) and the turn fails
— no retry-as-text, no dropping of parts. A bridge provider can reject by
completing with an error (`provider_complete` error), which is likewise
`provider_error`. `GenerationParams.extra` is not used for image mapping; its
reserved-key protection (`openai.rs:65`, `anthropic.rs:67`) already prevents
overriding `messages`.

## Security and data handling

- **Logging and redaction.** Image data, and any future image URL, are
  content: never included in `AxiomError.message`, `ProviderError`, tracing
  fields, `diagnostic` events, or `LogRecord.fields` (allow-list stays
  `AGENTS.md:318`, `AGENTS.md` §4.4). Validation errors report only the field
  name and the violated limit. Provider HTTP errors must not echo response
  bodies or request bodies (`AGENTS.md` §4.2). A dedicated test embeds a
  unique sentinel string in `source.data` (and in a base64-shaped token),
  triggers validation failures, provider errors, and a normal turn, and
  asserts the sentinel never appears in logs, diagnostics, or errors
  (`AGENTS.md:318`, §4.4). Base64 is also excluded from `Debug` output for
  `ContentPart`/`Message` where practical (custom `Debug` redacting `data`),
  so accidental formatting cannot leak it; tests assert the sentinel is
  absent from `format!("{:?}", message)`.
- **No URL handling in v2.** The runtime neither fetches nor proxies URLs or
  local paths; `source.kind: "url"` is rejected. If a URL kind is added later,
  it is pass-through only (runtime performs no request, no SSRF surface) and
  the URL is treated as secret-adjacent content for redaction because signed
  URLs carry credentials.
- **Memory amplification.** Base64 is validated and size-checked arithmetically
  without allocation, and the runtime never decodes it. The constants above
  bound every accepted message/turn/history payload; `provider.request` bridge
  JSON is the only large copy on the wire and is bounded by
  `MAX_MESSAGE_IMAGE_BYTES` + text. Hosts receive at most one such event per
  attempt.
- **Copies in history/export/bridge.** Inline base64 is stored in session
  history and returned by `export_messages` and `provider.request`; each copy
  costs memory proportional to the image. Documented so hosts choose limits
  and storage retention accordingly; the runtime does not silently strip
  images from export (requirement 5).
- **No keys involved.** Images do not change credential handling:
  `ProviderConfig` keys/headers remain backend-only.

## Compatibility, versioning, and migration

**Version decision**

- `schema_version` (event envelope) becomes **2**: `SCHEMA_VERSION: u32 = 2`
  (`AGENTS.md:11`). The event schema embeds `Message`/`ContentPart`, and
  `ContentPart`'s closed `oneOf` changes, so this is a breaking wire change
  under `AGENTS.md:207` / `ABI.md:79-80`.
- `abi_version` stays **1**: no C ABI function signature changes; the C ABI
  still passes UTF-8 JSON strings (`AGENTS.md` §2.5), and all new shapes are
  JSON content. `include/axiom/axiom.h` is unchanged. (STOP condition checked:
  no signature change is required.)
- New generated schema files: **`schema/config.v2.json`** and
  **`schema/events.v2.json`**, produced by
  `crates/axiom-core/examples/export_schema.rs` (currently writes
  `config.v1.json`/`events.v1.json`, `export_schema.rs:1,13-14`). The frozen
  v1 files (`schema/config.v1.json`, `schema/events.v1.json`) stay in the
  repository as frozen reference, byte-for-byte unchanged, and are no longer
  generated; `export_schema --check` verifies the v2 files. `schema/config.v1.json`
  and `schema/events.v1.json` remain available to hosts that have not migrated.
- Error codes are unchanged (add-only rule): validation failures use
  `invalid_argument`, unsupported provider/model uses `provider_error`.

**`AGENTS.md` amendment text (for the v2 implementation plan)**

Replace the decision #3 row (`AGENTS.md:56`) with:

> | 3 | Content accepts `{"type":"text","text":"…"}` and inline image parts
> `{"type":"image","source":{"kind":"base64","media_type":"image/png","data":"…"},"detail"?}`;
> image parts are valid only in `user` messages and `TurnInput.images` (never
> system/assistant/tool); MIME allow-list PNG/JPEG/WebP/GIF; limits
> `MAX_IMAGE_BYTES`=5 MiB, `MAX_IMAGES_PER_MESSAGE`=8,
> `MAX_MESSAGE_IMAGE_BYTES`/`MAX_TURN_IMAGE_BYTES`=20 MiB,
> `MAX_HISTORY_IMAGE_BYTES`=64 MiB; the runtime never fetches URLs; unknown
> image parts/providers fail explicitly, never silently drop; v1 text-only
> hosts/turns keep working; wire schema v2 (`config.v2.json`/`events.v2.json`,
> `schema_version = 2`) |

Amend §2.3 wire definitions (`AGENTS.md:96`) by adding:

> `ContentPart = {"type":"text","text"} | {"type":"image","source","detail"?}`
> with `source = {"kind":"base64","media_type":"image/png|image/jpeg|image/webp|image/gif","data"}`;
> `TurnInput = {text, images?: ImagePart[]}` (text may be blank only when
> `images` is non-empty); events keep assistant `message.completed` and
> `turn.completed.final_message` text-only; `StreamChunk` unchanged.

Amend §2.5 (`AGENTS.md:207`) to note that v2 wire/schema bump changes
`schema_version` to 2 without changing `abi_version` or ABI signatures, and
that hosts must accept the new envelope version and schema files.

**Release-script impacts** (`scripts/release.mjs`): stage runs
`export_schema --check` (`release.mjs:156`); copies schema files into the SDK
tree (`release.mjs:178-179`) and dist (`release.mjs:214-215`); `--verify`
requires exact repository hashes for named schema files (`release.mjs:281-284`);
the SDK required-file list names `schema/config.v1.json` and
`schema/events.v1.json` (`release.mjs:391-392`). The v2 implementation must
update all four to package **v1 (frozen) + v2** files, require both, and hash
both. `scripts/parity.mjs` loads `schema/events.v1.json` (`parity.mjs:132`);
it must load `schema/events.v2.json`.

**Migration**

- Text-only hosts: input JSON (`{"text":…}`, text-only `Message`) needs no
  change. They must accept event envelopes with `schema_version: 2` and switch
  to the v2 schema files. There is no input-level breaking change.
- Hosts adding images: construct image `ContentPart`s (or `TurnInput.images`),
  handle `invalid_argument`/`provider_error`, and ensure their bridge provider
  maps or rejects images.
- v1-only hosts that cannot take an envelope-version bump stay on the v1
  runtime release; the v1 schema files document the old contract. The v2
  runtime does not emit v1 envelopes (one version per release, matching
  `event.rs:345-348` rejection of mismatched versions).

**Staged implementation order** (for the follow-up plan)

1. Core types + schema: `ContentPart::Image`, `ImageSource`, `TurnInput.images`,
   limits constants, `export_schema` v2 output, frozen v1 files.
2. Validation: `validate_content`, `validate_history` updates,
   `SessionConfig::validate` history image total, contract tests.
3. Providers: OpenAI user content array mapping (text-only unchanged);
   Anthropic user block mapping; provider unit/fixture tests.
4. Runtime/events: stage `TurnInput` images into the user message; verify
   assistant/tool messages stay text-only; `SCHEMA_VERSION = 2`; bridge
   `ChatRequest` pass-through; no event-bus change.
5. C ABI: JSON pass-through only — no signature change; verify
   `include/axiom/axiom.h` byte-identical; update `ABI.md` compatibility note.
6. Bindings/types: Node TS types, Tauri/examples types; Qt/C++ docs only.
7. Living docs and examples: `docs/providers.md`, `docs/embedding.md`
   (image message shapes), `AGENTS.md` amendments, release scripts + parity
   schema path.
8. Contract vector(s) and parity: add an image scenario and run
   `scripts/parity.mjs` across Rust/Node/C++.
9. Delete this design doc and close the decision #3 update.

## Binding impact

- **Node (`bindings/axiom-napi`)**: messages are serde structs passed as napi
  values (no string round-trip); recompiling against the updated core types is
  sufficient at runtime. `ts/types.ts` `Message.content` (`types.ts:50`) must
  become a union `Array<TextPart | ImagePart>`; add `images?: ImagePart[]` to
  `TurnInput` and export `ImagePart`/`ImageSource` shapes. `SessionConfig`
  (`types.ts:73`) already passes `Message[]`. The events async iterable and
  bridge API signatures are unchanged; `provider.request` payloads may carry
  base64. `scripts/parity.mjs` normalization (`parity.mjs:72-105,172-189`)
  copies all fields recursively and needs no change other than the schema path
  (`parity.mjs:132`); its scenario loop reads every `*.json` in
  `tests/contracts/` (`parity.mjs:133`), so a new image scenario is picked up
  automatically.
- **Tauri (`crates/axiom-tauri`)**: commands already return/accept
  `axiom_core::Message` and `SessionConfig`/`TurnInput` via serde
  (`commands.rs:113`, `state.rs:142`); new parts serialize automatically. Only
  example frontend TS types and docs need updates. No command signature change.
- **C ABI (`crates/axiom-capi`)**: JSON content only; no exported function or
  struct changes; `axiom_submit` receives `TurnInput` JSON (with optional
  `images`), `axiom_session_create` receives `initial_messages` JSON, and
  `axiom_export_messages` returns the new `Message` JSON. Hosts must handle
  larger strings for image-bearing requests/exports. `ABI.md:79-80` notes the
  `schema_version` bump while `abi_version` remains 1.
- **C++ / Qt (`include/axiom/axiom.hpp`, `bindings/axiom-qt`)**: pass JSON
  strings and `QJsonObject`; no type restrictions beyond JSON; large
  `provider.request` events are handled as ordinary JSON. No header or class
  changes expected; update docs.
- **Release artifacts**: `scripts/release.mjs` schema lists/hashes and
  `scripts/parity.mjs` schema path (see above); `export_schema` output list.

## Test and fixture strategy

No executable tests in this spike; this is the test plan for the follow-up.

Core schema and validation (`crates/axiom-core/tests/contracts.rs`, updating
the v1-pinned assertions at `contracts.rs:494-503` and `contracts.rs:784`):

- `content_part` accepts text and valid base64 image parts for each allowed
  MIME type; rejects unknown `type`, unknown fields, `source.kind: "url"`,
  unsupported MIME, non-base64 data, whitespace/padding errors, missing
  `source` parts.
- Rejection cases for image in `system`, `assistant`, and `tool` messages
  (each returns `invalid_argument`).
- Size limits at and over boundary for each constant:
  `MAX_IMAGE_BYTES`, `MAX_IMAGES_PER_MESSAGE`, `MAX_MESSAGE_IMAGE_BYTES`,
  `MAX_TURN_IMAGE_BYTES`, `MAX_HISTORY_IMAGE_BYTES` (e.g. exactly-at-limit is
  valid, +1 byte is `invalid_argument`) — mirroring
  `turn_input_rejects_text_above_max_size` (`contracts.rs:289-300`).
- `TurnInput` accepts `{text}` unchanged and `{text:"", images:[…]}`; rejects
  blank text with no images and blank text with only invalid/empty images.
- `validate_history` accepts user messages with images and unchanged
  text-only histories (existing cases `contracts.rs:334-...` stay green);
  rejects image parts in disallowed roles and oversized total history.
- Schema export test: `config.v2.json` validates valid examples and rejects
  invalid ones; `events.v2.json` `$defs.ContentPart` contains the image
  variant (replacing the `image: false` assertion at `contracts.rs:784`);
  envelope `schema_version` const is 2.
- Serialization round-trip of `ContentPart::Image` and `Message` (both
  directions), and `Debug` output of a message with a sentinel base64 string
  contains no sentinel.

Provider tests (`crates/axiom-providers/tests/streaming.rs` with sanitized
fixtures under `crates/axiom-providers/tests/fixtures/` and local random-port
HTTP servers, pattern at `streaming.rs:20-29,43-78`):

- New sanitized fixtures: `openai_image_input.sse` and
  `anthropic_image_input.sse` (constructed, synthetic image bytes, source
  noted in `fixtures/README.md` per §3.2/§4.2).
- Request-body assertions via the local test server:
  - OpenAI text-only user message is byte/JSON-identical to v1 (string
    `content`); user with text+image produces the `image_url` data-URI array
    in part order with `detail` only when provided.
  - Anthropic text-only user message is unchanged (single text block); image
    parts produce `{"type":"image","source":{"type":"base64",…}}` in order;
    `detail` is not emitted; adjacent tool-result user blocks still merge
    (`push_blocks`).
- Byte-boundary SSE equivalence: run the new fixtures whole, byte-by-byte, and
  mixed-chunked (`ok_chunks` pattern, `streaming.rs:59-68`) and assert
  identical assembled events (invariant from §4.2).
- `preserve_thinking=true` send-back: assistant `anthropic_blocks` are still
  re-sent unchanged while user images are rebuilt from `ContentPart`; toggling
  `preserve_thinking` does not alter user image mapping.
- Provider rejection path: upstream error fixture for an image request maps to
  `provider_error` and no text-only retry is attempted.

Runtime and history tests (`crates/axiom-runtime/tests/` turns/sessions/store):

- Turn with `TurnInput.images` commits a user message whose content is
  text-then-images in order, exports verbatim via `export_messages`, and
  replays in a later request (round-trip through `ChatRequest`).
- Restore/`initial_messages` with images validates and restores identically;
  oversized history rejected before the session is exposed.
- `message.completed` and `turn.completed.final_message` never contain image
  parts (assistant output remains text-only); event stream shape unchanged
  apart from `schema_version` 2.
- Bridge test: `provider.request` contains the image parts; `provider_emit`
  streams text as before; the bridge rejects images with a completion error →
  `provider_error`.

Cross-language parity (`tests/contracts/` + `scripts/parity.mjs`):

- Add one scenario (e.g. `image.json`) using a tiny constructed PNG base64
  sentinel and a bridge script; expectations include the `provider.request`
  message content with the image part and exported messages matching. Parity
  picks up every `*.json` automatically (`parity.mjs:133`) and is updated to
  validate against `schema/events.v2.json` (`parity.mjs:132`). Normalization
  and expected-message comparison are unchanged (`parity.mjs:72-105,184-189`).
- Cross-language drivers (Rust contract runner, Node parity, C++ parity) must
  all pass the scenario; the Rust/Node/C++ message types must accept the image
  part in input JSON.

Redaction test (extends the observability suite, §4.4):

- Place a unique sentinel string in `source.data`, run a turn with a bridge
  provider that fails, trigger validation errors, and assert the sentinel is
  absent from: the log sink records, `diagnostic` events, `AxiomError`
  messages/JSON, provider stderr logging, and `Debug` formatting. Also assert
  it is absent from event payloads other than `provider.request` (and absent
  from events entirely for built-in providers).

Test invariants named for the follow-up: text-only byte identity; boundary
acceptance/rejection at every `MAX_*`; no image in system/assistant/tool;
no image bytes in logs/diagnostics/errors/Debug; no image bytes in events for
built-in providers; verbatim export round-trip; deterministic SSE assembly
across chunkings; single schema version (2) in every emitted envelope.

## Open questions for maintainer sign-off

1. **Inline base64 only vs also a URL source kind in v2?** Recommended: inline
   base64 only in v2; add `source.kind: "url"` later only as pass-through with
   no runtime fetch.
2. **May tool results carry images in v2?** Recommended: no; tool messages
   remain serialized text `ToolOutput` JSON. Revisit as a separate protocol
   change if a real host need exists.
3. **Events: inline data vs references?** Recommended: keep inline messages;
   v2 events carry no images anyway (assistant-only messages), so no event
   schema payload change and no reference/GC mechanism is needed. Revisit if
   model image output is ever added.
4. **Does v2 become a new set of schema files?** Recommended: yes —
   `schema/config.v2.json` and `schema/events.v2.json` generated; v1 files
   frozen and retained (and still packaged) for reference/migration.
5. **Is model image *output* in scope?** Recommended: no, deferred; v2 is
   input-only, and output would require new stream chunk variants plus a
   design for image bytes in `message.completed` events.
6. **Is the `detail` hint included?** Recommended: yes, optional
   `low|high|auto`, forwarded to OpenAI and ignored (documented) by Anthropic;
   no semantic content.
7. **Are the limits configurable?** Recommended: no in v2 — compile-time
   `MAX_*` constants only; configurability can be added compatibly later if a
   host needs a higher ceiling.
8. **`TurnInput` shape: `{text, images?}` vs replacing with `content:
   ContentPart[]`?** Recommended: `{text, images?}` — additive, keeps
   text-only input and validation errors unchanged; images are appended after
   the text part.
