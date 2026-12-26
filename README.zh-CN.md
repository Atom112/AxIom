<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/logos/axiom-mark-dark.svg">
    <img src="docs/logos/axiom-mark.svg" alt="AxIom" width="96" height="96">
  </picture>
</p>

<h1 align="center">AxIom</h1>

<p align="center"><strong>面向原生、桌面与 CLI 应用的可嵌入 Agent 运行时</strong></p>

<p align="center">
  <a href="README.md">English</a> · <strong>简体中文</strong>
</p>

AxIom 是一个使用 Rust 编写的进程内 Agent 运行时,提供完整的模型到工具调用闭环——云模型流式请求、
工具执行、会话管理、取消、子 Agent 与可观测性,同时将凭证、界面、存储和应用生命周期保留在宿主
应用手中。

同一套运行时会通过稳定的 C ABI 以及面向 Rust、C++/Qt、Node/Electron 与 Tauri v2 的一等语言绑定暴露
出来,让 CLI 工具、原生桌面应用、Electron 应用、Tauri 应用和 Rust 服务共享一致的 Agent 行为与事件契约。

## 为什么选择 AxIom

- **宿主掌控一切**——AxIom 运行在宿主进程内,API Key、工具、界面、持久化与生命周期都由应用自己
  决定。
- **完整的 Agent 循环**——流式模型调用、工具调度、迭代上限、用量统计与事务式历史提交均由运行时
  统一处理。
- **有界且不丢失的事件流**——每个会话提供有序、可重放的事件流,通过背压而不是静默丢弃或无界队列
  来保护内存。
- **全链路取消**——取消一个 Turn 会中断模型流、重试、工具调用、桥接与子 Agent,并收敛到唯一的
  终态事件。
- **可组合的子 Agent**——内置 `axiom_spawn_subagent` 工具,支持深度与并发限制、独立子会话事件流
  以及级联取消。
- **分层扩展能力**——Prompt Source、Turn Hook、Tool Provider、自定义存储与 Provider 桥接均可接入
  同一运行时,无需改动主循环。
- **安全的结构化观测**——Tracing Span 与日志 Sink 只输出生命周期元数据,密钥、请求头、Prompt、
  工具参数与模型输出不会进入诊断信息。

## 架构

```mermaid
flowchart LR
    Host["宿主应用<br/>界面 · CLI · 凭证 · 工具 · 存储"] --> Entry["嵌入层<br/>Rust · C ABI / C++ · Node/TS<br/>GUI 套件:Qt · Electron · Tauri"]
    Entry --> Runtime["AxIom 运行时<br/>Turn · Session · 事件 · 取消 · 子 Agent"]
    Runtime --> Providers["Provider 层<br/>OpenAI-compatible · Anthropic · 自定义桥接"]
    Runtime --> Tools["工具层<br/>Rust 工具 · 宿主工具 · 扩展"]
    Runtime --> Store["宿主集成<br/>SessionStore · 遥测 · 日志 Sink"]
```

AxIom 有意不内置 UI、沙箱、RAG 管线、数据库、MCP 实现或本地推理;这些能力应留在宿主应用中,或通过
工具、Prompt 与自定义存储集成。

## 核心能力

| 领域 | 能力 |
|---|---|
| Provider | OpenAI-compatible Chat Completions 与 Anthropic Messages 流式客户端、SSE 解码、统一重试策略、可取消请求 |
| Agent 循环 | 会话、Turn、Iteration、工具调用组装、并发控制、迭代上限、累计用量与事务式历史持久化 |
| 事件系统 | 会话内连续序号、有界可重放事件流、重订阅游标、背压、单消费者约束 |
| 工具与扩展 | Schema 校验工具注册表、Rust 工具与宿主工具、Prompt Source、Turn Hook、Tool Provider、自定义 `SessionStore` |
| 子 Agent | 深度与并发限制、独立子会话与事件流、独立取消、父子摘要事件 |
| 集成层 | 稳定 C ABI、C++17 RAII 封装、Node/TypeScript npm 绑定、CLI 宿主示例,以及 Qt6 Core / Electron / Tauri v2 集成套件 |
| 可观测性 | 统一 Tracing Span、结构化日志 Sink、脱敏诊断事件、便于指标采集的用量与错误元数据 |

## 支持的 Provider

| Provider | 协议 | 特性 |
|---|---|---|
| OpenAI-compatible | Chat Completions(`/chat/completions`) | 流式文本、推理内容、工具调用、用量统计、可配置网关 |
| Anthropic | Messages(`/messages`) | 流式文本、Thinking 块与可选签名保留、工具调用/结果、用量统计 |
| 自定义 | Rust `Provider` Trait 或宿主 Provider 桥接 | 进程内 Provider 或跨语言边界的宿主驱动流式输出 |

## 供应链与稳定性

CI 对每次变更执行 `cargo audit`（RustSec 通告）、`cargo deny`（许可证与重复依赖状况）、
clippy 以及完整的跨语言契约一致性测试套件（Rust、Node、C++ 基于共享向量）。
线上兼容性采用版本化管理：`schema_version`（事件/配置）与 `abi_version`（C ABI）
在未显式升版前仅做增量演进；错误码只增不减。兼容性规则与历史见
[C ABI 契约](crates/axiom-capi/ABI.md) 与 [CHANGELOG.md](CHANGELOG.md)。
漏洞报告入口：[SECURITY.md](SECURITY.md)。

## 嵌入方式

| 方式 | 入口 | 适用场景 |
|---|---|---|
| Rust | `axiom_runtime::Runtime` | 原生 Rust 服务、自定义 Agent 与 CLI 工具 |
| Node / TypeScript | `AgentRuntime`、`Session`、异步事件迭代器(`@axiom-native/agent`) | Node 服务、CLI 工具与沙箱化 Electron 应用 |
| C++17 | `axiom::Runtime`、`axiom::Session`、`axiom::EventStream` | 原生 C++ 宿主、CMake 工程与无界面进程 |
| C ABI | `libaxiom` + `include/axiom/axiom.h` | C 及其他语言运行时(FFI) |
| Qt6 套件 | `AxiomClient`,队列信号与线程池工具执行 | Qt 桌面应用 |
| Electron 套件 | 主进程 `AgentRuntime` 与沙箱化 Preload | Electron 桌面应用 |
| Tauri v2 套件 | `AgentState` 与 `axiom_*` 命令及 IPC Channel | Tauri 桌面应用 |

## 快速开始

包含 C/C++ 头文件、平台库与 CMake 配置的预构建 SDK 压缩包可从
[Releases](https://github.com/axiom-native/AxIom/releases) 页面获取。

C++ 宿主可通过 CMake 直接接入：

```cmake
find_package(AxIom CONFIG REQUIRED) # 需要 Qt 时添加 COMPONENTS Qt 并链接 AxIom::qt
add_executable(my_agent main.cpp)
target_link_libraries(my_agent PRIVATE AxIom::cpp)
```

Rust 宿主直接添加运行时 crate（MSRV：Rust 1.85，edition 2024）：

```sh
cargo add axiom-agent-runtime
```

Node / Electron 宿主安装绑定包（平台二进制以 `optionalDependencies` 形式分发；
Electron 仅在主进程中加载 addon）：

```sh
npm install @axiom-native/agent
```

平台子包布局与 Electron 沙箱规则见 [Node 绑定 README](bindings/axiom-napi/README.md)。

随后在后端创建运行时、注册 Provider 与工具、创建会话、提交 Turn,并消费会话事件流即可。
[嵌入指南](docs/embedding.md)提供了各语言绑定(Rust、Node/TypeScript、C++17、C ABI)、CLI 宿主
配方以及 GUI 集成套件(Qt、Electron、Tauri v2)的完整集成流程,包括工具回填、Provider 桥接、
子会话事件流和关闭顺序。

## 文档

- [**axiomcore.wiki**](https://axiomcore.wiki/)——托管文档站：各已发布版本的指南、教程与 API 参考，支持中英双语
- [文档索引](docs/README.md)——本地文档的组织方式与各主题的权威来源
- [架构](docs/architecture.md)——运行时边界、组件、生命周期、Turn、事件与持久化
- [嵌入指南](docs/embedding.md)——各接入方式的宿主集成模式
- [Provider](docs/providers.md)——内置 Provider 配置、流式协议、重试与桥接
- [会话与事件](docs/sessions-and-events.md)——会话配置、Turn 执行、事件契约与背压
- [工具与扩展](docs/tools-and-extensions.md)——工具注册表、宿主回填、扩展点与子 Agent
- [可观测性](docs/observability.md)——Tracing Span、日志记录与 OTel 映射
- [配置 Schema](schema/config.v2.json)——运行时、Provider、会话与 Profile 配置（冻结的 v1 文件仍随包发布，仅供参考）
- [事件 Schema](schema/events.v2.json)——事件信封与负载定义
- [C ABI 契约](crates/axiom-capi/ABI.md)——稳定的跨语言边界与版本规则
- [示例](examples/)——Rust CLI、Node CLI、Electron、Tauri 与 Qt 宿主应用
- [更新日志](CHANGELOG.md)——发布历史与兼容性说明

## 许可证

AxIom 基于 [Apache-2.0](LICENSE) 许可证发布。
