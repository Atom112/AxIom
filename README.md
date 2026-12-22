# AxIom

AxIom is an in-process, embeddable agent runtime library written in Rust, with a stable C ABI and
first-class adapters for C++/Qt, Electron/Node, and Tauri v2. It owns cloud provider streaming (OpenAI-
compatible Chat Completions and Anthropic Messages), retries, the agent/tool loop, sessions, bounded
event streams, cancellation, subagents, extensions, host stores, provider bridges, and structured
telemetry. It deliberately ships no UI, sandbox, RAG, database, MCP implementation, or local inference.

- License: Apache-2.0
- Frozen v1 contract: `docs/adr/0001-v1.md`, `AGENTS.md`, `schema/*.v1.json`
- Embedding guide: `docs/embedding.md`
- Observability mapping: `docs/observability.md`
- C ABI contract: `crates/axiom-capi/ABI.md`

## Workspace

| Path | Purpose |
|---|---|
| `crates/axiom-core` | Wire model, errors, config, events, traits, schema export, contract vectors validation |
| `crates/axiom-providers` | OpenAI-compatible + Anthropic streaming clients, SSE decoder, `RetryPolicy` |
| `crates/axiom-runtime` | Runtime/Session/Turn/Iteration, bounded event bus, tools, bridges, extensions, subagent, store, telemetry |
| `crates/axiom-capi` | Stable C ABI (`libaxiom`), cbindgen header, CMake packaging |
| `crates/axiom-tauri` | Optional Tauri v2 `AgentState` and commands |
| `bindings/axiom-napi` | Node/Electron addon + TypeScript API |
| `bindings/axiom-qt` | Qt6 Core `AxiomClient` adapter |
| `include/axiom` | Generated C header and C++17 RAII wrapper |
| `tests/contracts` | Shared five scenario contract vectors (text, tool, tool-error, cancel, subagent) |
| `examples/` | Electron, Tauri, and Qt host examples |
| `scripts/` | Name preflight, cross-language parity, release staging/verification |

## Quick verification (Windows x64 MSVC)

```sh
cargo test -p axiom-agent-core --lib --test contracts
cargo test -p axiom-agent-providers --test retry --test streaming
cargo test -p axiom-agent-runtime --test contracts --test sessions --test events --test turns --test tools --test bridge --test extensions --test store --test subagent --test telemetry
cargo test -p axiom-agent-capi --test ffi --lib
node scripts/names.mjs --check
```

C ABI and C++/CMake (use an x64 MSVC developer environment for Ninja):

```sh
cmake -S . -B build/sdk -G Ninja -DCMAKE_BUILD_TYPE=Release -DAXIOM_BUILD_QT=OFF
cmake --build build/sdk
ctest --test-dir build/sdk -R '^(c_|cpp_)' --no-tests=error --output-on-failure
cmake --install build/sdk --prefix build/install
cmake -S tests/consumer -B build/consumer -G Ninja -DAxIom_DIR:PATH=build/install/lib/cmake/AxIom
cmake --build build/consumer
ctest --test-dir build/consumer --no-tests=error --output-on-failure
```

Node/Electron:

```sh
npm --prefix bindings/axiom-napi ci
npm --prefix bindings/axiom-napi run build
npm --prefix bindings/axiom-napi test
npm --prefix bindings/axiom-napi run parity
npm --prefix bindings/axiom-napi run pack:platform
npm --prefix examples/electron ci
npm --prefix examples/electron run smoke
```

Cross-language parity and release rehearsal:

```sh
node scripts/parity.mjs
node scripts/release.mjs --stage
node scripts/release.mjs --verify
```

Qt (`AXIOM_BUILD_QT=ON`) and Tauri real-WebView smoke require their platform toolkits (Qt6 Core;
WebView2/Xcode CLI/WebKitGTK) and are exercised in the CI matrix. External publication (crates.io/npm/
GitHub Release) is gated: nothing in this repository claims package names or publishes without explicit
authorization and verified scope ownership (`release/names.json`). The current local selection uses the
unscoped fallback npm family `axiom-agent-node` because `@axiom` scope ownership is unverified.
