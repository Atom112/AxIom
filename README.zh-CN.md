<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/logos/axiom-mark-dark.svg">
    <img src="docs/logos/axiom-mark.svg" alt="AxIom logo" width="96" height="96">
  </picture>
</p>

<h1 align="center">AxIom</h1>

<p align="center"><strong>进程内、可嵌入的 Agent 运行时库</strong></p>

<p align="center">
  <a href="README.md">English</a> · <strong>简体中文</strong><br>
  <a href="docs/logos/axiom-dark.svg">完整 Logo（深色背景）</a> · <a href="docs/logos/axiom-icon.svg">应用图标</a> · <a href="docs/logos/axiom-mark.svg">图形标志（浅色背景）</a> · <a href="docs/logos/axiom-mark-dark.svg">图形标志（深色背景）</a>
</p>

AxIom 是一个使用 Rust 编写的进程内、可嵌入 Agent 运行时库,提供稳定的 C ABI 以及 C++/Qt、
Electron/Node 和 Tauri v2 适配层。它负责云模型流式请求(OpenAI-compatible Chat Completions 与
Anthropic Messages)、重试、Agent/工具调用循环、会话、有界事件流、取消、子 Agent、扩展点、宿主
存储、Provider 桥接和结构化观测;明确不包含 UI、沙箱、RAG、内置数据库、MCP 实现或本地推理。

- 许可证:[Apache-2.0](LICENSE)
- Agent 指南与冻结契约:[AGENTS.md](AGENTS.md)、[schema/config.v1.json](schema/config.v1.json)、[schema/events.v1.json](schema/events.v1.json)
- 嵌入指南:[docs/embedding.md](docs/embedding.md)
- 可观测性映射:[docs/observability.md](docs/observability.md)
- C ABI 契约:[crates/axiom-capi/ABI.md](crates/axiom-capi/ABI.md)
- Logo:[完整 Logo（深色背景）](docs/logos/axiom-dark.svg) · [应用图标](docs/logos/axiom-icon.svg) · [图形标志（浅色背景）](docs/logos/axiom-mark.svg) · [图形标志（深色背景）](docs/logos/axiom-mark-dark.svg)

<h2 align="center">工作区结构</h2>

| 路径 | 职责 |
|---|---|
| `crates/axiom-core` | 线协议类型、错误、配置、事件、trait、Schema 导出与契约向量校验 |
| `crates/axiom-providers` | OpenAI-compatible 与 Anthropic 流式客户端、SSE 解码、`RetryPolicy` |
| `crates/axiom-runtime` | Runtime/Session/Turn/Iteration、有界事件总线、工具、桥接、扩展、子 Agent、存储、观测 |
| `crates/axiom-capi` | 稳定 C ABI(`libaxiom`)、cbindgen 头文件、CMake 打包 |
| `crates/axiom-tauri` | 可选 Tauri v2 `AgentState` 与命令 |
| `bindings/axiom-napi` | Node/Electron 原生插件与 TypeScript API |
| `bindings/axiom-qt` | Qt6 Core `AxiomClient` 适配器 |
| `include/axiom` | 生成的 C 头文件与 C++17 RAII 封装 |
| `tests/contracts` | 五份共享契约向量(text、tool、tool-error、cancel、subagent) |
| `tests/{c,cpp,qt,consumer}` | C ABI 冒烟、C++ parity/RAII、Qt 适配器与外部消费工程测试 |
| `examples/` | Electron、Tauri 与 Qt 宿主示例 |
| `scripts/` | 名称预检、跨语言对拍、发布 staging/verify、发布门禁 |
| `docs/` | 嵌入指南、可观测性指南与 Logo 资源 |

<h2 align="center">快速验证(Windows x64 MSVC)</h2>

```sh
cargo test -p axiom-agent-core --lib --test contracts
cargo test -p axiom-agent-providers --test retry --test streaming
cargo test -p axiom-agent-runtime --test contracts --test sessions --test events --test turns --test tools --test bridge --test extensions --test store --test subagent --test telemetry
cargo test -p axiom-agent-capi --test ffi --lib
node scripts/names.mjs --check
```

<h3 align="center">C ABI 与 C++/CMake</h3>

使用 x64 MSVC 开发者环境配合 Ninja:

```sh
cmake -S . -B build/sdk -G Ninja -DCMAKE_BUILD_TYPE=Release -DAXIOM_BUILD_QT=OFF
cmake --build build/sdk
ctest --test-dir build/sdk -R '^(c_|cpp_)' --no-tests=error --output-on-failure
cmake --install build/sdk --prefix build/install
cmake -S tests/consumer -B build/consumer -G Ninja -DAxIom_DIR:PATH=build/install/lib/cmake/AxIom
cmake --build build/consumer
ctest --test-dir build/consumer --no-tests=error --output-on-failure
```

<h3 align="center">Node 与 Electron</h3>

```sh
npm --prefix bindings/axiom-napi ci
npm --prefix bindings/axiom-napi run build
npm --prefix bindings/axiom-napi test
npm --prefix bindings/axiom-napi run parity
npm --prefix bindings/axiom-napi run pack:platform
npm --prefix examples/electron ci
npm --prefix examples/electron run smoke
```

<h3 align="center">跨语言对拍与发布演练</h3>

```sh
node scripts/parity.mjs
node scripts/release.mjs --stage
node scripts/release.mjs --verify
```

<h3 align="center">Qt 与 Tauri</h3>

Qt(`AXIOM_BUILD_QT=ON`)和 Tauri 真实 WebView smoke 依赖对应平台工具链(Qt6 Core;
WebView2/Xcode CLI/WebKitGTK),由 CI 矩阵覆盖。Qt 示例使用已安装 SDK 的 `AxIom::qt` CMake 组件;
Tauri 示例通过路径依赖链接本地 `axiom-agent-tauri` crate。

<h2 align="center">平台与发布状态</h2>

Linux x64 glibc 2.35 在 Ubuntu 22.04 上验证;macOS 需要对应 CI runner 与 WebView 工具链。
外部发布(crates.io/npm/GitHub Release)受门禁保护:在未获得明确授权且 scope 所有权未验证时,
本仓库不抢注名称、不执行发布(`release/names.json`)。当前本地选择使用非 scope 的 fallback npm
系列 `axiom-agent-node`,因为 `@axiom` scope 所有权尚未验证。
