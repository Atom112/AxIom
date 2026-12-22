<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/logos/axiom-mark-dark.svg">
    <img src="docs/logos/axiom-mark.svg" alt="AxIom logo" width="96" height="96">
  </picture>
</p>

<h1 align="center">AxIom</h1>

<p align="center"><strong>In-process, embeddable agent runtime library</strong></p>

<p align="center">
  <strong>English</strong> · <a href="README.zh-CN.md">简体中文</a><br>
  <a href="docs/logos/axiom.svg">Full logo</a> · <a href="docs/logos/axiom-mark.svg">Icon mark</a>
</p>

AxIom is an in-process, embeddable agent runtime library written in Rust, with a stable C ABI and
first-class adapters for C++/Qt, Electron/Node, and Tauri v2. It owns cloud provider streaming
(OpenAI-compatible Chat Completions and Anthropic Messages), retries, the agent/tool loop, sessions,
bounded event streams, cancellation, subagents, extensions, host stores, provider bridges, and
structured telemetry. It deliberately ships no UI, sandbox, RAG, database, MCP implementation, or local
inference.

- License: [Apache-2.0](LICENSE)
- Agent guide and frozen contract: [AGENTS.md](AGENTS.md), [schema/config.v1.json](schema/config.v1.json), [schema/events.v1.json](schema/events.v1.json)
- Embedding guide: [docs/embedding.md](docs/embedding.md)
- Observability mapping: [docs/observability.md](docs/observability.md)
- C ABI contract: [crates/axiom-capi/ABI.md](crates/axiom-capi/ABI.md)
- Logos: [full logo (dark backgrounds)](docs/logos/axiom-dark.svg) · [app icon](docs/logos/axiom-icon.svg) · [mark (light backgrounds)](docs/logos/axiom-mark.svg) · [mark (dark backgrounds)](docs/logos/axiom-mark-dark.svg)

<h2 align="center">Workspace</h2>

| Path | Purpose |
|---|---|
| `crates/axiom-core` | Wire model, errors, config, events, traits, schema export, contract-vector validation |
| `crates/axiom-providers` | OpenAI-compatible and Anthropic streaming clients, SSE decoder, `RetryPolicy` |
| `crates/axiom-runtime` | Runtime/Session/Turn/Iteration, bounded event bus, tools, bridges, extensions, subagents, store, telemetry |
| `crates/axiom-capi` | Stable C ABI (`libaxiom`), cbindgen header, CMake packaging |
| `crates/axiom-tauri` | Optional Tauri v2 `AgentState` and commands |
| `bindings/axiom-napi` | Node/Electron addon and TypeScript API |
| `bindings/axiom-qt` | Qt6 Core `AxiomClient` adapter |
| `include/axiom` | Generated C header and C++17 RAII wrapper |
| `tests/contracts` | Shared five-scenario contract vectors (text, tool, tool-error, cancel, subagent) |
| `tests/{c,cpp,qt,consumer}` | C ABI smoke, C++ parity/RAII, Qt adapter, and external consumer tests |
| `examples/` | Electron, Tauri, and Qt host examples |
| `scripts/` | Name preflight, cross-language parity, release staging/verification, publication gate |
| `docs/` | Embedding and observability guides plus logo assets |

<h2 align="center">Quick Verification (Windows x64 MSVC)</h2>

```sh
cargo test -p axiom-agent-core --lib --test contracts
cargo test -p axiom-agent-providers --test retry --test streaming
cargo test -p axiom-agent-runtime --test contracts --test sessions --test events --test turns --test tools --test bridge --test extensions --test store --test subagent --test telemetry
cargo test -p axiom-agent-capi --test ffi --lib
node scripts/names.mjs --check
```

<h3 align="center">C ABI and C++/CMake</h3>

Use an x64 MSVC developer environment for Ninja:

```sh
cmake -S . -B build/sdk -G Ninja -DCMAKE_BUILD_TYPE=Release -DAXIOM_BUILD_QT=OFF
cmake --build build/sdk
ctest --test-dir build/sdk -R '^(c_|cpp_)' --no-tests=error --output-on-failure
cmake --install build/sdk --prefix build/install
cmake -S tests/consumer -B build/consumer -G Ninja -DAxIom_DIR:PATH=build/install/lib/cmake/AxIom
cmake --build build/consumer
ctest --test-dir build/consumer --no-tests=error --output-on-failure
```

<h3 align="center">Node and Electron</h3>

```sh
npm --prefix bindings/axiom-napi ci
npm --prefix bindings/axiom-napi run build
npm --prefix bindings/axiom-napi test
npm --prefix bindings/axiom-napi run parity
npm --prefix bindings/axiom-napi run pack:platform
npm --prefix examples/electron ci
npm --prefix examples/electron run smoke
```

<h3 align="center">Cross-language Parity and Release Rehearsal</h3>

```sh
node scripts/parity.mjs
node scripts/release.mjs --stage
node scripts/release.mjs --verify
```

<h3 align="center">Qt and Tauri</h3>

Qt (`AXIOM_BUILD_QT=ON`) and Tauri real-WebView smoke require their platform toolkits (Qt6 Core;
WebView2/Xcode CLI/WebKitGTK) and are exercised in the CI matrix. The Qt example uses the installed
`AxIom::qt` CMake component; the Tauri example links the local `axiom-agent-tauri` crate.

<h2 align="center">Platform and Publication Status</h2>

Linux x64 glibc 2.35 validation is performed on Ubuntu 22.04; macOS requires the corresponding CI
runner and WebView toolchain. External publication (crates.io/npm/GitHub Release) is gated: nothing in
this repository claims package names or publishes without explicit authorization and verified scope
ownership (`release/names.json`). The current local selection uses the unscoped fallback npm family
`axiom-agent-node` because `@axiom` scope ownership is unverified.
