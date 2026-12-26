<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/logos/axiom-mark-dark.svg">
    <img src="docs/logos/axiom-mark.svg" alt="AxIom" width="96" height="96">
  </picture>
</p>

<h1 align="center">AxIom</h1>

<p align="center"><strong>Embeddable agent runtime for native, desktop, and CLI applications</strong></p>

<p align="center">
  <strong>English</strong> · <a href="README.zh-CN.md">简体中文</a>
</p>

AxIom is an in-process agent runtime written in Rust. It provides the complete model-to-tool loop —
provider streaming, tool execution, sessions, cancellation, subagents, and observability — while leaving
credentials, UI, storage, and application lifecycle under host control.

One runtime exports a stable C ABI and first-class bindings for Rust, C++/Qt, Node/Electron, and
Tauri v2, so the same agent behavior and event contract can power CLI tools, native desktop apps,
Electron apps, Tauri apps, and Rust services.

## Why AxIom

- **Host-owned by design** — AxIom runs inside your process. Your application keeps API keys, tools,
  UI, persistence, and lifecycle decisions.
- **Complete agent loop** — streaming provider calls, tool scheduling, iteration limits, usage
  accounting, and staged history commit are handled by one runtime.
- **Bounded, lossless events** — every session exposes ordered, replayable event streams with
  backpressure instead of silent drops or unbounded queues.
- **Cancellation everywhere** — cancelling a turn interrupts provider streams, retries, tool calls,
  bridges, and child agents, then drains to a single terminal state.
- **Composable subagents** — a built-in `axiom_spawn_subagent` tool with depth and concurrency limits,
  independent child streams, and cascading cancellation.
- **Extensible at every layer** — prompt sources, turn hooks, tool providers, custom stores, and
  provider bridges plug into the same runtime without forking the main loop.
- **Secure observability** — structured tracing and log sinks expose lifecycle metadata only; keys,
  headers, prompts, tool arguments, and model output stay out of diagnostics.

## Architecture

```mermaid
flowchart LR
    Host["Host application<br/>UI · CLI · credentials · tools · storage"] --> Entry["Embedding surface<br/>Rust · C ABI / C++ · Node/TS<br/>GUI kits: Qt · Electron · Tauri"]
    Entry --> Runtime["AxIom runtime<br/>turns · sessions · events · cancellation · subagents"]
    Runtime --> Providers["Providers<br/>OpenAI-compatible · Anthropic · custom bridge"]
    Runtime --> Tools["Tools<br/>Rust tools · host tools · extensions"]
    Runtime --> Store["Host integration<br/>SessionStore · telemetry · log sink"]
```

AxIom deliberately ships no UI, sandbox, RAG pipeline, database, MCP implementation, or local inference.
Those concerns stay in the host application or integrate through tools, prompts, and custom stores.

## Capabilities

| Area | What AxIom provides |
|---|---|
| Providers | OpenAI-compatible Chat Completions and Anthropic Messages streaming clients, SSE decoding, unified retry policy, cancellation-aware requests |
| Agent loop | Sessions, turns, iterations, tool-call assembly, concurrency control, max iterations, cumulative usage, staged history persistence |
| Events | Per-session contiguous sequence numbers, bounded replayable streams, resubscription cursors, backpressure, single-consumer enforcement |
| Tools & extensions | Schema-validated tool registry, Rust and host tools, prompt sources, turn hooks, tool providers, custom `SessionStore` |
| Subagents | Depth and concurrency limits, isolated child sessions and event streams, independent cancellation, parent/child summary events |
| Integrations | Stable C ABI, C++17 RAII wrapper, Node/TypeScript npm binding, CLI host examples, Qt6 Core / Electron / Tauri v2 integration kits |
| Observability | Unified tracing spans, structured log sink, sanitized diagnostic events, metrics-friendly usage and error metadata |

## Supported providers

| Provider | Protocol | Highlights |
|---|---|---|
| OpenAI-compatible | Chat Completions (`/chat/completions`) | Streaming text, reasoning content, tool calls, usage, configurable gateways |
| Anthropic | Messages (`/messages`) | Streaming text, thinking blocks with optional signed preservation, tool use/results, usage |
| Custom | Rust `Provider` trait or host provider bridge | In-process providers or host-driven streaming across language boundaries |

Providers beyond the two built-ins are out of scope for this release: custom protocols use the host
provider bridge or the Rust `Provider` trait. See
[Writing a host provider bridge for another protocol](docs/providers.md#writing-a-host-provider-bridge-for-another-protocol)
for the host-side recipe.

## Supply chain and stability

CI gates every change on `cargo audit` (RustSec advisories), `cargo deny`
(licenses and duplicate-dependency posture), clippy, and the full
cross-language contract parity suite (Rust, Node, C++ over shared vectors).
Wire compatibility is versioned: `schema_version` (events/config) and
`abi_version` (C ABI) evolve additively unless explicitly bumped; error codes
are add-only. See the [C ABI contract](crates/axiom-capi/ABI.md) and
[CHANGELOG.md](CHANGELOG.md) for the compatibility rules and history.
Vulnerability reporting: [SECURITY.md](SECURITY.md).

## Embedding surfaces

| Surface | Entry point | Best for |
|---|---|---|
| Rust | `axiom_runtime::Runtime` | Native Rust services, custom agents, and CLI tools |
| Node / TypeScript | `AgentRuntime`, `Session`, async event iterators (`@axiom-native/agent`) | Node services, CLI tools, and sandboxed Electron apps |
| C++17 | `axiom::Runtime`, `axiom::Session`, `axiom::EventStream` | Native C++ hosts, CMake projects, and headless processes |
| C ABI | `libaxiom` + `include/axiom/axiom.h` | C and other language runtimes via FFI |
| Qt6 kit | `AxiomClient` with queued signals and thread-pool tool execution | Qt desktop applications |
| Electron kit | main-process `AgentRuntime` with sandboxed preload | Electron desktop applications |
| Tauri v2 kit | `AgentState` and `axiom_*` commands with IPC channels | Tauri desktop applications |

## Getting started

Prebuilt SDK archives with C/C++ headers, platform libraries, and CMake configuration are available on
the [Releases](https://github.com/axiom-native/AxIom/releases) page.

C++ hosts can consume the SDK through CMake:

```cmake
find_package(AxIom CONFIG REQUIRED) # add COMPONENTS Qt to link AxIom::qt
add_executable(my_agent main.cpp)
target_link_libraries(my_agent PRIVATE AxIom::cpp)
```

Rust hosts add the runtime crate directly (MSRV: Rust 1.85, edition 2024):

```sh
cargo add axiom-agent-runtime
```

Node / Electron hosts install the binding package (platform binaries arrive
as `optionalDependencies`; Electron loads the addon only in the main
process):

```sh
npm install @axiom-native/agent
```

See [Node bindings README](bindings/axiom-napi/README.md) for the platform
package layout and the Electron sandbox rules.

From there, construct a runtime in the backend, register providers and tools, create a session, submit a
turn, and consume the session's event stream. The [embedding guide](docs/embedding.md) covers complete
integration flows for every language binding (Rust, Node/TypeScript, C++17, C ABI), the CLI host
recipes, and the GUI integration kits (Qt, Electron, Tauri v2), including tool backfill, provider
bridges, child streams, and shutdown ordering.

## Documentation

- [**axiomcore.wiki**](https://axiomcore.wiki/) — hosted documentation site: guides, tutorials, and API reference for every released version, in English and Chinese
- [Documentation index](docs/README.md) — how the local docs are organized and where each topic lives
- [Architecture](docs/architecture.md) — runtime boundary, components, lifecycle, turns, events, and persistence
- [Embedding guide](docs/embedding.md) — host integration patterns for every binding
- [Providers](docs/providers.md) — built-in provider configuration, streaming, retry, and bridges
- [Sessions and events](docs/sessions-and-events.md) — session configuration, turn execution, event contract, and backpressure
- [Tools and extensions](docs/tools-and-extensions.md) — tool registry, host backfill, extensions, and subagents
- [Observability](docs/observability.md) — tracing spans, log records, and OTel mapping
- [Configuration schema](schema/config.v2.json) — runtime, provider, session, and profile configuration (frozen v1 files remain packaged for reference)
- [Event schema](schema/events.v2.json) — wire event envelope and payload definitions
- [C ABI contract](crates/axiom-capi/ABI.md) — stable cross-language boundary and versioning rules
- [Examples](examples/) — Rust CLI, Node CLI, Electron, Tauri, and Qt host applications
- [Changelog](CHANGELOG.md) — release history and compatibility notes

## License

AxIom is licensed under [Apache-2.0](LICENSE).
