# AxIom documentation

## Purpose

The files under `docs/` hold version-coupled reference material and host integration guidance that
travel with the runtime. The repository `README.md` / `README.zh-CN.md` files are the product entry
points; a future static documentation site will publish and expand this local set.

## Document map

| Document | Audience | Scope |
|---|---|---|
| [Architecture](architecture.md) | Runtime and adapter developers | Runtime boundary, component split, lifecycle, turn model, event and persistence overview |
| [Embedding](embedding.md) | Host application developers | Verified integration flows for Rust, Node/TypeScript, C++17, and the C ABI, plus GUI integration kits (Electron, Tauri v2, Qt6) and CLI host recipes |
| [Providers](providers.md) | Host and provider integrators | Built-in provider configuration, streaming behavior, retry policy, and provider bridges |
| [Sessions and events](sessions-and-events.md) | Host and runtime developers | Session configuration, multimodal turn input and image limits, turn execution, session context, event contract, backpressure, cancellation, and stores |
| [Tools and extensions](tools-and-extensions.md) | Tool and extension authors | Tool registry and validation, host backfill, extension hooks, actions, approvals, and subagents |
| [Observability](observability.md) | Host observability integrators | Tracing spans, log sink, diagnostics events, redaction, and OTel mapping |
| [C ABI contract](../crates/axiom-capi/ABI.md) | C ABI and binding authors | Exported symbols, ownership, threading, error codes, and compatibility rules |
| [Examples](../examples/) | Host application developers | Runnable host examples: Rust CLI, Node CLI, Electron, Tauri v2, and Qt6 |

## Source-of-truth map

| Topic | Canonical repository files |
|---|---|
| Runtime, provider, session, profile, and subagent configuration | [`schema/config.v2.json`](../schema/config.v2.json), [`crates/axiom-core/src/config.rs`](../crates/axiom-core/src/config.rs) |
| Event envelope, payloads, and wire model | [`schema/events.v2.json`](../schema/events.v2.json), [`crates/axiom-core/src/event.rs`](../crates/axiom-core/src/event.rs), [`crates/axiom-core/src/model.rs`](../crates/axiom-core/src/model.rs) |
| Error codes and ABI surface | [`crates/axiom-core/src/error.rs`](../crates/axiom-core/src/error.rs), [`crates/axiom-capi/ABI.md`](../crates/axiom-capi/ABI.md), [`include/axiom/axiom.h`](../include/axiom/axiom.h) |
| Provider clients, SSE, and retry policy | [`crates/axiom-providers/src/`](../crates/axiom-providers/src/) |
| Runtime behavior | [`crates/axiom-runtime/src/`](../crates/axiom-runtime/src/) |
| Observability fields and log sink | [`crates/axiom-core/src/telemetry.rs`](../crates/axiom-core/src/telemetry.rs), [`crates/axiom-runtime/src/telemetry.rs`](../crates/axiom-runtime/src/telemetry.rs) |
| Contract vectors | [`tests/contracts/`](../tests/contracts/) |
| Host examples | [`examples/`](../examples/) |

## Versioning and release packaging

These docs target wire/schema v2 (the frozen v1 schema files remain packaged for reference) and ABI v1.
Wire and ABI evolution follows the compatibility rules in [`AGENTS.md`](../AGENTS.md) Section 2 and
[`crates/axiom-capi/ABI.md`](../crates/axiom-capi/ABI.md).

[`scripts/release.mjs`](../scripts/release.mjs) copies `docs/embedding.md` and `docs/observability.md`
into the SDK archive `docs/` directory, and copies and verifies `docs/embedding.md` as `dist/embedding.md`.
Do not rename or move those two files without updating release staging and verification in the same
change. The other documents in this set are repository and future site docs, not SDK-packaged artifacts.

## Documentation conventions

- Docs are written in English; [`README.zh-CN.md`](../README.zh-CN.md) links to this English set.
- Behavior changes update the affected docs in the same change.
- Do not duplicate complete JSON Schema field tables; summarize behavior and link to
  [`schema/config.v2.json`](../schema/config.v2.json) and [`schema/events.v2.json`](../schema/events.v2.json).
- Use relative links for repository files and keep product `README*.md` files free of verification
  progress narratives.

Repository process references: [`CONTRIBUTING.md`](../CONTRIBUTING.md) and [`AGENTS.md`](../AGENTS.md)
are contributor workflow material, not product reading material.
