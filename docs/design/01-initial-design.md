# AxIom 初步方案（供实现规划代理细化）

- 状态：Draft v1（已确认边界，待细化为实现方案）
- 日期：2026-12-22
- 许可证：Apache-2.0
- 用途：本文档是后续实现规划的唯一事实来源。细化代理应在此文档基础上，把第 8 节每个工作包（WP）展开为一个或多个可执行的实现计划；第 9 节未定项必须在计划中显式冻结。

---

## 1. 定位

**一句话**：AxIom 是一个用 Rust 编写、以 C ABI 为稳定边界、面向 GUI 应用开发者的**进程内可嵌入 agent 运行时库**（in-process embedded agent runtime library）。它负责：模型供应商客户端、agent 主循环、工具调用循环、会话与事件流、子 agent、扩展点。**不负责**：UI、记忆/RAG、权限审批、沙箱、本地推理、进程管理。

与通用 agent 软件（OpenClaw 类）的区别是技术路线：
- OpenClaw 类：外部进程 + 协议（skill/MCP/CLI）让用户在各软件间切换，目标软件需为其做适配。
- AxIom：宿主应用链接一个库，工具就是宿主进程内的函数/对象；模型调用与循环在宿主的后台线程中运行，不阻塞宿主 UI 或计算线程（如视频渲染）。

### 1.1 v1 边界

| 纳入 v1 | 不在 v1（保留扩展位） |
|---|---|
| OpenAI-compatible + Anthropic 云 API 流式客户端；重试；取消 | 本地推理（llama.cpp/ONNX）、Responses API 专有特性 |
| 会话（Session）、轮次（Turn）、模型调用迭代、工具调用循环 | 权限审批、沙箱、能力声明 |
| 事件流（文本/推理增量、工具调用、用量、错误等） | 记忆/RAG、向量库 |
| 工具注册（JSON Schema + 异步执行回调） | UI 组件 |
| 子 agent（subagent） | 多 agent 编排 DAG |
| 扩展接口：提示词贡献、工具提供者、轮次钩子、会话存储、自定义 Provider 注入 | Skill 包格式（提供接口，不定义格式） |
| 宿主持久化接口（加载/导出消息，或订阅提交事件） | 内置数据库 |
| 结构化日志/tracing 钩子 | 内置 OTel exporter（文档给出映射） |
| Electron/TS、Tauri/Rust、Qt/C++ 绑定与独立分发包 | Swift/Kotlin/Python/C#/WASM（C ABI 预留） |

### 1.2 设计原则

1. **内核与 FFI 分离**：`axiom-core` 纯 Rust 库；`axiom-capi` 只做 C ABI 转换；各语言绑定是薄层。
2. **宿主线程不可被占用**：Rust 自持 tokio 后台运行时（独立线程池），所有 API 立即返回。
3. **单向事件 + 句柄回调**：Rust 不调用宿主函数指针（除可选日志回调）；宿主需要知道的事、需要宿主完成的事，都通过**拉取事件流 + 按句柄回填结果**。
4. **结构化载荷统一 UTF-8 JSON + JSON Schema**；ABI 只传句柄、整数、错误码和 JSON 字符串。
5. **内存与 panic**：所有跨边界内存归 Rust 所有，宿主必须调用对应 `free`；panic 不跨 FFI。

---

## 2. 统一术语

| 术语 | 标识符 | 定义 |
|---|---|---|
| Runtime | `Runtime` / `axiom_runtime_t` | 一个进程内运行时实例；拥有后台 tokio 运行时、Provider 注册表、工具注册表、会话表 |
| Provider | `Provider` / `provider_id` | 模型供应商客户端抽象；内置 openai-compatible、anthropic；可注入自定义 |
| Agent Profile | `AgentProfile` | 创建会话时的配置：`provider_id`、`model`、`system_prompt`、生成参数、启用的工具过滤、`max_iterations` 等 |
| Session | `Session` / `session_id: u64` | 一段对话上下文，持有消息历史；由宿主创建/删除；子 agent 使用子会话 |
| Turn | `turn_id: u64` | 一次用户输入触发的完整执行，包含 1..N 次模型迭代与工具调用 |
| Iteration | `iteration` | 一次模型请求 + 其工具调用的执行 |
| Tool | `ToolSpec` + `Tool` | 工具声明（name/description/JSON Schema）与执行器 |
| Invocation | `invocation_id: u64` | 一次具体工具调用；由事件请求宿主执行，宿主通过句柄回填 |
| Event | `Event` | 带 `seq` 的结构化事件，按会话有序、无损、可背压 |
| Stream | `EventStream` / `axiom_stream_t` | 宿主拉取某会话事件的游标 |
| Extension | `PromptSource` / `TurnHook` / `ToolProvider` / `SessionStore` | Rust 级扩展 trait；FFI 仅暴露其中必要部分 |

---

## 3. 架构

### 3.1 分层图

```mermaid
flowchart TB
  subgraph host[宿主应用进程]
    UI[宿主 UI / 业务线程]
    QT[Qt/C++ 宿主<br/>axiom.hpp + axiom-qt]
    EL[Electron/Node 宿主<br/>@axiom/agent napi]
    TT[Tauri/Rust 宿主<br/>axiom + axiom-tauri]
  end

  subgraph bindings[绑定层]
    CAP[axiom-capi<br/>C ABI 稳定边界]
    NAPI[axiom-napi<br/>napi-rs]
    RUST[axiom-runtime 直接调用<br/>（Tauri）]
  end

  subgraph core[Rust 核心]
    RT[axiom-runtime<br/>循环/会话/事件/工具/子agent]
    PROV[axiom-providers<br/>OpenAI-compatible / Anthropic]
    CORE[axiom-core<br/>类型/trait/错误/事件schema]
  end

  QT --> CAP
  EL --> NAPI
  TT --> RUST
  CAP --> RT
  NAPI --> RT
  RUST --> RT
  RT --> CORE
  PROV --> CORE
  RT --> PROV
  UI -. 拉取事件 / 回填工具结果 .-> bindings
```

### 3.2 Crate / 制品布局

| 制品 | 类型 | 说明 |
|---|---|---|
| `axiom-core` | crate | 领域类型、trait、错误码、事件定义、JSON Schema 源 |
| `axiom-providers` | crate | OpenAI-compatible（含 base_url、自定义 headers）、Anthropic；SSE 解析、重试、取消 |
| `axiom-runtime` | crate | 循环、会话、事件总线、工具注册、子 agent、扩展钩子；自持 tokio runtime |
| `axiom-capi` | crate，产出 `cdylib`/`staticlib` + `include/axiom/axiom.h` | C ABI 与句柄/内存规则 |
| `axiom-cpp` | 头文件包（`include/axiom/axiom.hpp`） | C++ RAII 封装；CMake package config |
| `axiom-qt` | 可选 C++ 适配层（依赖 Qt6 Core） | `QObject` 客户端、信号转发、工具注册辅助 |
| `axiom-napi` | npm 包（napi-rs） | Node/Electron 主进程绑定；平台子包 |
| `axiom-tauri` | crate | Tauri v2 状态与事件转发适配（feature 可选） |
| 未来 `axiom-uniffi` | crate | 为 Swift/Kotlin/Python 生成绑定（v1 不做） |

---

## 4. 核心领域模型与 Rust 接口（细化依据）

```rust
// axiom-core（示意签名，供实现计划落定）
pub struct SessionId(pub u64);
pub struct TurnId(pub u64);
pub struct InvocationId(pub u64);

pub enum Role { System, User, Assistant, Tool }
pub enum ContentPart { Text(String) /* 预留 Image 等 */ }
pub struct ToolCall { pub id: String, pub name: String, pub arguments: serde_json::Value }
pub struct Message {
    pub role: Role,
    pub content: Vec<ContentPart>,
    pub tool_calls: Vec<ToolCall>,
    pub tool_call_id: Option<String>,
    pub name: Option<String>,
}
pub struct ToolSpec { pub name: String, pub description: String, pub parameters: serde_json::Value }

pub struct ChatRequest {
    pub model: String,
    pub messages: Vec<Message>,
    pub tools: Vec<ToolSpec>,
    pub params: GenerationParams, // temperature, max_tokens, extra
}
pub enum StreamChunk {
    TextDelta(String),
    ReasoningDelta(String),
    ToolCallDelta { index: u32, id: Option<String>, name: Option<String>, arguments_delta: String },
    Usage(Usage),
    Finish { reason: FinishReason },
}

#[async_trait]
pub trait Provider: Send + Sync {
    fn id(&self) -> &str;
    async fn stream_chat(&self, req: ChatRequest, cancel: CancellationToken)
        -> Result<BoxStream<'static, Result<StreamChunk>>, ProviderError>;
}

#[async_trait]
pub trait Tool: Send + Sync {
    fn spec(&self) -> ToolSpec;
    async fn call(&self, args: serde_json::Value, ctx: ToolContext)
        -> Result<ToolOutput, ToolError>; // ToolOutput = JSON 结果 + is_error
}

pub trait SessionStore: Send + Sync {
    async fn load(&self, id: SessionId) -> Result<Vec<Message>>;
    async fn append(&self, id: SessionId, msgs: &[Message]) -> Result<()>;
    async fn delete(&self, id: SessionId) -> Result<()>;
}
```

### 4.1 循环语义（规范）

- `session.submit(input)` 返回 `turn_id`，立即返回；同一会话同一时刻只允许一个活动 Turn，冲突返回 `session_busy`（可选配置 FIFO 排队，默认关闭）。
- 一次 Turn 内：构建请求（system prompt ← `AgentProfile` + 启用的 `PromptSource`）→ 流式消费 Provider → 收集 assistant 消息与工具调用 → 若有工具调用，逐个/并发（可配，默认串行=1）执行并追加 tool 消息 → 下一 iteration，直到无工具调用、达到 `max_iterations` 或被取消。
- 取消：`session.cancel(turn_id)` 触发协作式取消：中止流、对未完成 Invocation 发出取消事件（宿主后续回填被忽略）、Turn 以 `turn.cancelled` 结束。
- Provider 错误：可重试错误（429/5xx/网络）按可配策略退避重试并发出 `provider.retry` 事件；最终失败发 `turn.failed`。

### 4.2 事件模型

信封：`{ "seq": u64, "session_id": u64, "turn_id": u64|null, "ts_ms": u64, "type": "...", "data": {...} }`

| type | data 要点 |
|---|---|
| `session.created` | `session_id, parent_session_id?, profile` |
| `turn.started` | `turn_id` |
| `iteration.started` | `turn_id, iteration` |
| `text.delta` / `reasoning.delta` | `delta`（流式输出，宿主自行渲染） |
| `message.completed` | 完整 `message`（该 iteration 的 assistant 消息） |
| `tool.invocation_requested` | `invocation_id, tool_call_id, tool_name, arguments`（宿主无处理器时需回填） |
| `tool.completed` | `invocation_id, tool_call_id, is_error, result/error` |
| `provider.request`（仅桥接 Provider） | `request_id, provider_id, request` |
| `provider.retry` | `attempt, delay_ms, error` |
| `turn.completed` | `reason: complete|max_iterations`, `final_message`, `usage` |
| `turn.failed` / `turn.cancelled` | `error` / `turn_id` |
| `subagent.started` / `subagent.finished` | `parent_session_id, child_session_id, invocation_id, status` |
| `diagnostic` | 非致命警告/日志（可选） |

事件语义：
- 按 `session_id` 严格有序、不丢失；订阅者有界缓冲（默认 4096 条），满时对生产者形成背压而非丢弃。
- 每个事件带 `seq` 供宿主断点校验（从 1 单调递增）。
- 每会话同一时刻单消费者（`EventStream`）。

### 4.3 子 agent（subagent）

- 内置工具名 `axiom_spawn_subagent`，参数：`{ "task": string, "profile_overrides"?: { system_prompt?, model?, tools? } }`，结果为其最终回答文本（作为父级 tool result）。
- 运行时为子任务创建子 Session：`parent_session_id` 关联；子会话事件发到子会话自己的事件流（宿主如需展示可订阅子会话事件）；父调用方默认等待子完成。
- 深度上限默认 3，并发上限可配；递归由深度限制阻断。
- 子会话使用同一 Runtime 的 Provider 与工具注册表（可经 `profile_overrides.tools` 过滤）。
- 子 agent 作为普通工具存在，因此可被禁用、替换或扩展。

### 4.4 扩展点

| 扩展点 | 形态 | 用途 |
|---|---|---|
| `PromptSource` | Rust trait，每 Turn 贡献 system/user 上下文片段 | Skill 注入、动态上下文 |
| `TurnHook` | Rust trait，`before_iteration` / `after_iteration` / `on_tool_call`（可观测或改写/短路） | 审计、策略、模拟测试 |
| `ToolProvider` | Rust trait，动态提供 `Tool` 集合 | MCP 适配（可选 crate）、技能自带工具 |
| `SessionStore` | Rust trait（异步加载/追加/删除） | 宿主持久化；默认内存实现 |
| Provider 注册/注入 | Rust `Provider` trait；FFI 走 `provider.request` 事件 + `provider.emit` 回填 | 企业网关、自定义模型 |
| 可观测性 | core 内置 `tracing` span/event；C ABI 暴露可选日志回调；`diagnostic` 事件 | OTel 由宿主/可选 crate 接入 |

Skill 不在本方案定义格式：一个 Skill 是应用通过 `ToolProvider` + `PromptSource`（+ 可选资源目录）构建的扩展单元，接口留给上层。

---

## 5. 跨语言 ABI 与绑定方案

### 5.1 Pull-Event + Resolve-Handle 模型（B.5 决策）

- **Rust → 宿主**：只通过会话事件流。宿主主动拉取：`axiom_stream_poll(stream, timeout_ms, &buf)`，返回 ≤N 条 JSON 事件或超时。
- **宿主 → Rust 异步完成**：按句柄回填：
  - `axiom_tool_complete(runtime, invocation_id, result_json)`
  - `axiom_provider_emit(runtime, request_id, chunk_json)`
  - `axiom_provider_complete(runtime, request_id, error?)`
- **不在 C ABI 中接收宿主回调**（除可选日志回调）。理由：避免跨线程回调进入宿主框架的限制、重入死锁与线程亲和问题；宿主在何种线程、以何种方式执行工具完全由宿主决定（Qt 用 `QThread` + `QMetaObject::invokeMethod`，Node 用异步函数，Tauri 用 tokio task）。
- **取消**：`session.cancel` + `CancellationToken`。
- **同步命令错误**：返回 `int32_t` 错误码 + `axiom_last_error(runtime)`（线程局部错误描述）。

### 5.2 C ABI 函数集（v1 草案）

```c
// 元信息
uint32_t axiom_abi_version(void);                 // = 1
const char* axiom_version(void);                  // semver 字符串，静态生命周期
const char* axiom_last_error(const axiom_runtime_t*); // 线程局部，下一次调用前有效

// 生命周期
axiom_runtime_t* axiom_runtime_create(const char* config_json);
int32_t axiom_runtime_shutdown(axiom_runtime_t*);
void axiom_runtime_free(axiom_runtime_t*);

// 会话
int32_t axiom_session_create(axiom_runtime_t*, const char* session_config_json, uint64_t* out_session_id);
int32_t axiom_session_delete(axiom_runtime_t*, uint64_t session_id);
int32_t axiom_session_list(axiom_runtime_t*, char** out_sessions_json);
axiom_stream_t* axiom_session_subscribe(axiom_runtime_t*, uint64_t session_id, uint64_t after_seq);
int32_t axiom_session_submit(axiom_runtime_t*, uint64_t session_id, const char* input_json, uint64_t* out_turn_id);
int32_t axiom_session_cancel(axiom_runtime_t*, uint64_t session_id, uint64_t turn_id);
int32_t axiom_session_export_messages(axiom_runtime_t*, uint64_t session_id, char** out_messages_json);

// 事件流
int32_t axiom_stream_poll(axiom_stream_t*, uint32_t timeout_ms, char** out_events_json); // 0=有事件/1=超时/<0=错误
void axiom_stream_close(axiom_stream_t*);

// 工具与 Provider 回填
int32_t axiom_tool_register(axiom_runtime_t*, const char* tool_spec_json);
int32_t axiom_tool_unregister(axiom_runtime_t*, const char* name);
int32_t axiom_tool_complete(axiom_runtime_t*, uint64_t invocation_id, const char* result_json);
int32_t axiom_provider_register_bridge(axiom_runtime_t*, const char* bridge_config_json);
int32_t axiom_provider_emit(axiom_runtime_t*, uint64_t request_id, const char* chunk_json);
int32_t axiom_provider_complete(axiom_runtime_t*, uint64_t request_id, const char* error_json_or_null);

// 内存
void axiom_string_free(char*);
void axiom_events_free(char*);
```

### 5.3 C ABI 规则（写入 `axiom-capi/ABI.md`）

- 所有字符串 UTF-8；入参为 `const char*` NUL 结尾 JSON；出参为 Rust 分配，必须用对应 `free`。
- 句柄对线程安全；`EventStream` 单消费者。
- 函数失败返回负错误码；JSON 错误码枚举：`invalid_argument`、`invalid_state`、`not_found`、`session_busy`、`provider_error`、`cancelled`、`internal`、`abi_mismatch`。
- 所有导出函数用 `catch_unwind` 包裹；编译 `panic=unwind`，在 FFI 边界转 `internal` 错误。
- 结构体不跨 FFI（除句柄与原始类型）；新增 JSON 字段为兼容变更，破坏性变更升 `abi_version`。
- 可选 `axiom_set_log_callback(level, target, message, fields_json)` 仅用于日志，不保证线程。

### 5.4 绑定策略（C.7 决策）

- **C ABI 为唯一稳定底线**（C++/Qt、未来语言都经它）。
- **Rust/Tauri 直接依赖 `axiom-runtime`**。
- **Node/Electron 用 napi-rs 直接绑定 `axiom-runtime`**（不走 C ABI，避免 JSON 双序列化并保留 Rust→JS 的 `ThreadsafeFunction` 流式体验）。
- C++ 封装手写（RAII 句柄、`std::string`；JSON 库由宿主选择，不强制）；Qt 适配层独立，仅依赖 Qt6 Core。
- 不选 UniFFI/Diplomat 作为 C++ 方案（不覆盖 C++/Qt 对象模型，无法满足 QObject 集成）；未来 Swift/Kotlin/Python 可另建 `axiom-uniffi` facade。
- 语义一致性由**共享 JSON Schema + 跨语言契约测试**保证。

### 5.5 各宿主适配要点

- **Electron**：`.node` 仅加载于主进程（渲染进程沙箱/上下文隔离下不可直接加载原生模块）；工具处理器在主进程用异步 JS 函数注册；渲染进程通过 `contextBridge` + IPC 与主进程转发事件（提供参考示例 `@axiom/agent/electron` 文档，不内嵌 UI）。
- **Tauri (v2)**：`axiom-tauri` 提供 `AgentState`（`manage`）、命令式 API，事件经 `AppHandle::emit` 或 `Channel` 推给前端；Rust 工具闭包直接注册；前端工具可通过“后端发事件 → 前端 invoke 命令回填”模式接入。
- **Qt/C++**：`axiom-qt` 提供 `AxiomClient : QObject`：后台 `QThread` 运行 `axiom_stream_poll(→250ms)`，以 `Qt::QueuedConnection` 发 `event(const QJsonObject&)`、`toolRequested(quint64 invocation, const QString& name, const QJsonObject& args)` 信号；提供 `completeTool`、`registerHandler` 辅助；工具回调在自定义线程池执行，绝不在 GUI 线程同步阻塞。

---

## 6. 打包、分发、版本（C.8 决策）

| 目标 | 分发 |
|---|---|
| Rust | crates.io：`axiom-core`、`axiom-providers`、`axiom-runtime`、`axiom-capi`、`axiom-tauri`（命名前做可用性检查并预留） |
| Node/Electron | npm：`@axiom/agent` + 平台可选依赖（win32-x64-msvc、darwin-arm64/x64、linux-x64-gnu），由 napi-rs 构建 |
| Qt/C++ | GitHub Releases 产物：`include/axiom/{axiom.h,axiom.hpp}` + 预编译库（win-x64-msvc DLL+lib、macOS universal dylib、linux-x64-gnu so）+ `AxIomConfig.cmake`；后续提交 vcpkg/Conan |
| Python 等 | 不在 v1；C ABI 已可被 cffi/UniFFI 包装 |

- **动态库 vs 静态库**：C++/Qt 默认动态库（避免 MSVC CRT/allocator 不一致、便于插件共享）；提供静态库选项；Rust/Tauri 静态链接 crate；Node 由 `.node` 内含静态核心。
- **版本**：所有制品单一 semver；`abi_version` 整数与事件 JSON `schema_version` 独立；错误码只增不删。
- **平台矩阵**：Windows x64(MSVC)、macOS arm64 + x64、Linux x64(glibc)；arm64/Linux 后续。

---

## 7. 测试与验收策略

- 契约测试：MockProvider（脚本化 chunk 序列）+ Mock/Host 工具，覆盖循环全路径（纯文本、单/多工具、工具错误、`max_iterations`、取消、重试、usage 聚合、子 agent 深度/并发限制、`session_busy`）。
- 事件序列快照测试（规范化 JSON 后比对）。
- C ABI 冒烟：C 程序（cc 编译）走完 `create → subscribe → submit → poll → tool_complete → turn.completed`。
- 绑定一致性：同一组脚本化场景在 Node/C++ 绑定上断言相同事件序列（parity）。
- 真实 Provider 用录制 SSE fixture 测试解析，CI 不访问网络。
- 每个实现计划必须带可执行验收命令与期望输出。

---

## 8. 工作分解（WP，可直接细化为多个实现计划）

| WP | 内容 | 依赖 |
|---|---|---|
| WP-00 | 仓库基座：workspace、Apache-2.0、CI、ADR/Schema 目录、crate/npm 名称可用性检查、`CONTRIBUTING` | — |
| WP-01 | `axiom-core`：类型/trait/错误/事件模型 + `schema/events.v1.json`、`schema/config.v1.json` | — |
| WP-02 | `axiom-providers`：OpenAI-compatible、Anthropic 流式 + 重试/取消 + SSE fixtures | WP-01 |
| WP-03 | `axiom-runtime`：后台运行时、Session/Turn/Iteration、事件总线与背压、HostTool 桥、内置内存 SessionStore、取消 | WP-01, WP-02 |
| WP-04 | `axiom-capi`：C ABI + 内存/错误/panic 规则 + C 冒烟测试 + `ABI.md` | WP-03 |
| WP-05 | C++ RAII 封装 + `axiom-qt`（QObject/QThread 适配）+ CMake 打包 + Qt 示例 | WP-04 |
| WP-06 | `axiom-napi` + npm 多平台构建 + Electron 主进程/渲染进程示例 | WP-03 |
| WP-07 | `axiom-tauri` + Tauri 示例（命令、事件、前端工具回填） | WP-03 |
| WP-08 | Subagent：内置工具、子会话事件、深度/并发限制 | WP-03 |
| WP-09 | 扩展点：`PromptSource`/`TurnHook`/`ToolProvider`/`SessionStore`、Provider 桥（含 FFI 侧 provider 回填） | WP-03 |
| WP-10 | 可观测性：tracing span 规范 + 日志回调 + OTel 映射文档 | WP-03 |
| WP-11 | 发布工程：CI 矩阵、版本策略、GitHub Release 产物、npm/crates 发布、文档与示例集 | WP-04..07 |

建议执行顺序：WP-00/01 → WP-02 → WP-03 → WP-04 → (WP-05, WP-06, WP-07 可并行) → WP-08/09/10 → WP-11。

注意：WP-08/09 的事件与配置字段需在 WP-01 的 Schema 中预先预留，避免后期破坏兼容。

---

## 9. 待细化决策（附推荐默认值）

| # | 问题 | 推荐默认 |
|---|---|---|
| 1 | 工具调用并发度 | 默认串行 `1`，配置可调；结果按调用顺序追加 |
| 2 | 同会话并发 Turn | 默认返回 `session_busy`，可配 FIFO 排队 |
| 3 | 消息内容类型 | v1 仅文本；Schema 预留 `image` 变体 |
| 4 | 推理内容（reasoning）回传策略 | 流式展示，默认不回传历史；按 Anthropic 需要时保存签名块作为可选项 |
| 5 | 事件签名/批量 | `poll` 每次最多 64 条；序列号从 1 单调递增 |
| 6 | 运行时线程数 | 默认 `min(4, cores)`，`RuntimeConfig` 可配 |
| 7 | 子 agent 默认上限 | 深度 3、每 Runtime 并发 4；工具名 `axiom_spawn_subagent` |
| 8 | Provider 列表 | v1：OpenAI-compatible + Anthropic；Gemini 后续 |
| 9 | 错误重试 | 429/5xx/网络错误，最多 3 次指数退避 + jitter，可配 |
| 10 | C ABI 名称与 npm/crate 名 | 需实际检查占用，若冲突用 `axiom-agent-*` 前缀；先占位 |
| 11 | 子会话事件订阅 | 宿主主动 `session.subscribe(child_id)`；父会话仅发 `subagent.started/finished` |
| 12 | Windows 动态库命名 | `axiom.dll` + `axiom.lib` 导入库；SONAME `libaxiom.so.1` |

---

## 10. 已确认的产品边界（需求来源，细化时不得扩大或缩小）

| 项 | 结论 |
|---|---|
| 核心范围 | 仅「provider 客户端、工具循环、会话/事件」等基础能力；无需记忆/RAG；必须包含 subagent；不内置权限审批与沙箱 |
| UI | 不做 UI 组件；仅提供输入/输出数据接口（流式文本等），呈现方式由宿主决定 |
| Provider 注入 | 允许宿主注入自定义 Provider |
| 异步模型 | 必须全异步；由 Rust 内部起后台线程，绝不阻塞宿主线程（如视频渲染） |
| 首批宿主 | Electron、Tauri、Qt；其他框架后续 |
| 分发 | 独立包，经 npm/crates.io 等分发（C++ 走 GitHub Releases + CMake）；动态/静态库按第 6 节 |
| 生态兼容 | 尽可能兼容 MCP 等生态，但 AxIom 本身不是 MCP 实现；v1 不内置 MCP（通过 `ToolProvider` 可接适配器） |
| 核心实现 | 自研核心，不包装 rig/swiftide 等框架 |
| 模型来源 | 仅云 API；许可证 Apache-2.0 |
| 状态持久化 | 提供接口，由宿主决定 |
| 可观测 | 面向宿主的结构化事件流 + tracing/OTel 映射钩子 |
| 命名 | “AxIom” 仅为品牌命名，无技术约束 |

---

## 附录 A：调研参考（设计取舍依据）

- Octos（Rust agent harness kernel，内核分层）— https://github.com/octos-org/octos
- esp-claw Claw Agent Framework（Rust runtime 经 C ABI 嵌入，事件流/生命周期/ownership/ABI 约定）— https://github.com/espressif/esp-claw/blob/e410e9ebbdbde78e414691907456a61d4b6905f0/agent-framework/docs/api/c-api.md
- Fusion 嵌入指南（C ABI、abi_version、错误码、string_free）— https://raw.githubusercontent.com/Qi4l-Labs/fusion/refs/heads/fusion/docs/embedding.md
- edagents/ed（Rust embedded agent SDK；ed-agent / ed-agent-tauri / ed-agent-ffi / ed-acp / ed-mcp）— https://github.com/edagents/ed
- AMD GAIA C++ Agent Framework（单语言原生 port 的对照）— https://raw.githubusercontent.com/amd/gaia/e5d8f2c20a0235d4fe0b1fddf56766a613ad3f7c/docs/guides/cpp.mdx
- AriaAgent / llmqore（Qt/C++ 生态零散实现）— https://github.com/dqsjqian/AriaAgent ，https://github.com/palm1r/llmqore
- Yumi（跨语言 edge tool host，WebSocket 注册）— https://pypi.org/project/yumi-agent/0.0.3/
- atomic-agent（Tauri sidecar，stdin/stdout NDJSON）— https://github.com/AtomicBot-ai/atomic-agent/blob/v0.1.11/README.md
- OpenClaw 嵌入指南（子进程 + WebSocket gateway 路线对照）— https://docs.openclaw.ai/zh-CN/gateway/embedding.md
- Agent Client Protocol（ACP，agent↔宿主 JSON-RPC）— https://agentclientprotocol.com/get-started/architecture.md
- Microsoft.Extensions.AI（语言内统一抽象 + middleware 先例）— https://learn.microsoft.com/vi-vn/dotnet/ai/ai-extensions
- rig / swiftide / AutoAgents / fastclaw（Rust 同语言 agent 框架）— https://rig.rs ，https://github.com/bosun-ai/swiftide ，https://github.com/liquidos-ai/AutoAgents ，https://docs.rs/fastclaw/0.1.0/src/fastclaw/lib.rs.html
- FFI 工具链：UniFFI、napi-rs、Diplomat、WeaveFFI — https://mozilla.github.io/uniffi-rs/ ，https://napi.rs ，https://manishearth.github.io/blog/2026/06/14/diplomat-multi-language-ffi-for-rust-libraries/ ，https://weaveffi.com/comparison.html
- GitHub Copilot runtime 迁 Rust 的 C ABI 小表面积实践 — https://techreport.ngo/ai-ml/migrating-the-github-copilot-runtime-to-rust-using-copilot/
- MCP 官方 SDK（Rust）— https://modelcontextprotocol.io
