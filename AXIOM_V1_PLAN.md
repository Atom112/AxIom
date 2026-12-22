# AxIom v1 开发计划｜Agent 执行手册

## 背景与交付目标

基线 `57fed8e` 只有 `docs/design/01-initial-design.md`（Draft v1），没有可复用实现、清单、构建命令或测试。目标是从零交付 Apache-2.0 的 Rust 进程内异步 Agent 库，让 Electron、Tauri、Qt 宿主都能完成「提交 → 云端流式响应 → 宿主工具 → 继续推理 → 终态」，并支持取消、子会话、宿主持久化、自定义 Provider 和可观测性。按设计 §1、§10 自研核心，不添加 UI 组件、进程托管、本地推理、RAG、内置数据库、权限/沙箱、MCP 实现、Skill 格式、编排 DAG 或其他语言绑定。

## 执行索引

这是一个可拆派的完整计划，每个 WP 是一张任务单；先读公共契约和本包前置，再执行对应章节。下文除上述设计文档外的仓库路径、接口、命令和测试均为**待创建的目标**，不是已存在或已通过的能力。开始前比对设计 §4–§10 与当前仓库；前序 WP 已提供的符号直接复用，不另建第二套协议。若设计已改且与冻结契约冲突，保留已有工作，列出冲突字段和受阻 WP，先做不受影响的包。

|批次|任务及直接依赖|交接条件|
|---|---|---|
|A|WP-00 基座 → WP-01 领域和协议|可构建的工作区、可验证的 v1 契约|
|B|WP-02 两个云客户端 ← 01；WP-03 运行时 ← 01、02|离线走通工具闭环、取消、事件背压|
|C|WP-09 扩展与桥接 ← 03；WP-08 子会话 ← 03、09；WP-10 观测 ← 03，可与 09 的独立模块并行|核心能力齐备，桥接可供 C 端无密钥验收|
|D|WP-04 C ABI ← 08、09、10；WP-06 Node/Electron、WP-07 Tauri 可与 04 并行，均依赖 C 批次|三个入口复用同一 Runtime 和同一测试向量|
|E|WP-05 C++/Qt ← 04；WP-11 集成分发 ← 00–10 全部通过|安装后外部消费、跨语言对拍、发布演练|

把 09、10 提前到 04 之前，避免先导出空的 Provider/日志接口，也让 C 冒烟无需真实 API。单 Agent 按表顺序执行；并行时每包只改所属子树，集成 Agent 独占根清单、锁文件、CI、共享 Schema/向量以及 `axiom-runtime` 的入口和循环接线；09/08/10 的接线按此顺序合入。各包交接必须带实际命令、平台、结果、制品路径和阻塞项，失败项不得标为通过，依赖包等前置验收通过才开始。

## 事实锚点

- `docs/design/01-initial-design.md:97–166`：制品边界、Rust 类型与 trait 原型。
- 同文 `168–219`：循环、事件、子会话与扩展语义；`223–298`：C 函数原型和各宿主线程模型。
- 同文 `301–384`：分发矩阵、测试要求、WP 清单、12 个待冻结项及产品边界。
- [crates.io 查询](https://crates.io/api/v1/crates/axiom-core) 已返回同名 `axiom-core` 记录；原名其余四个 crate 和 [npm 主包](https://registry.npmjs.org/@axiom%2fagent) 查询返回 HTTP 404。404 只表示未见公开记录，不代表拥有命名空间或已预留。

## 公共契约：冻结设计 §9 的 12 项

|#|v1 决策|执行与证明|
|---|---|---|
|1|`tool_concurrency=1`，可调；并发完成不改变历史中的调用顺序|03 逆序回填|
|2|`turn_policy="reject"` 返回 `session_busy`；显式 `"fifo"` 才分配排队轮次|03 排队及取消|
|3|只接受 `{"type":"text","text":"…"}`；Schema 在 `$defs` 用不可匹配的 `image:false` 占位，不开放图片输入|01 反例|
|4|`reasoning.delta` 只展示，不进入普通历史；仅 Anthropic 可选 `preserve_thinking=true` 按原顺序保留带签名的原生块用于回传|01、02、03|
|5|每会话 `seq` 从 1 连续递增，单消费者，每批 1–64 条，未读容量默认 4096|03、04|
|6|`worker_threads` 缺省取 `min(4, available_parallelism)`，探测失败取 1，可显式指定正整数|03|
|7|`axiom_spawn_subagent`，根深度 0，最多下探 3 层，同一 Runtime 最多 4 个活跃子任务|08|
|8|内置仅 `openai-compatible`（Chat Completions）与 `anthropic`（Messages）；自定义走 Rust trait 或桥接|02、09|
|9|429、5xx、网络故障，首次请求之外最多重试 3 次，可配指数退避与 jitter；已经产出 chunk 后不重放|02、03|
|10|Rust 发布包统一 `axiom-agent-{core,providers,runtime,capi,tauri}`；目录仍用设计的 `axiom-*`，C 前缀 `axiom_`；npm 首选 `@axiom/agent`，冲突或无 scope 权限用 `axiom-agent-node`|00 名称门禁、11 发布演练|
|11|宿主收到 `subagent.started` 主动按 `child_session_id` 订阅；父流只报告子任务起止和自身工具生命周期，不镜像子流|08、各宿主示例|
|12|Windows x64 MSVC：`axiom.dll` + 导入库 `axiom.lib`，静态库另名 `axiom_static.lib`；Linux SONAME `libaxiom.so.1`；macOS `@rpath/libaxiom.dylib`|04、05、11|

**已确定的消费方式**：未订阅、断开和正在消费的会话一律有界无损；未读满时暂停生产，不覆写、不用无限内存。裸 API 宿主必须持续拉取长任务和需要宿主回填的子流，否则父任务会等待。所有示例自动订阅并拉取每个子流（包含嵌套子流），不要求展示内容。

## A｜建立可执行基线

### WP-00 · 工作区、名称与验证入口

1. 在根建立虚拟 Cargo workspace（Rust stable、edition 2024、resolver 3，`[workspace.package] version="0.1.0"`、`license="Apache-2.0"`，dev/release 均 `panic="unwind"`）。首个成员 `crates/axiom-core` 先实现 `pub const SCHEMA_VERSION: u32 = 1` 及 01 的错误码枚举与数值映射，不建空库；01 直接复用。后续成员随实际代码加入并维护 `Cargo.lock`。发布间依赖并列相对 `path` 与版本；依赖键如 `axiom-core` 配 `package="axiom-agent-core"`，导入名 `axiom_core`，显式 `[lib] name="axiom_core"`，其余同理，C 库例外名 `axiom`。`axiom-napi` 与独立示例不发 crates.io。
2. 交付根 `LICENSE`（Apache-2.0 全文）、`CONTRIBUTING.md`（构建前置、提交契约与离线测试入口）、`docs/adr/0001-v1.md`（冻结表、命名记录与协议兼容原则）、`schema/`（01 写入实体文件）和 `.github/workflows/ci.yml`。CI 从工作区元数据检查起，每个包加入时启用对应验收，不在空目录运行未来命令。所有命令默认从仓库根执行，使用 Rust stable/Cargo、Node 22 LTS + npm、CMake ≥3.24、Ninja、C11/C++17 编译器；Windows 进 x64 MSVC 开发环境。依赖获取和注册表预检独立于测试，测试用本地向量，无云端请求、无真实密钥。
3. 新建 `scripts/names.mjs` 用 Node 内置 fetch 逐项查 `https://crates.io/api/v1/crates/<name>`（带项目 User-Agent）、`https://registry.npmjs.org/<编码包名>`。五个 `axiom-agent-*`、npm 主包两候选及首选的四个平台包在规划预检均返回 404；实施时重查全部候选及其 `-win32-x64-msvc`、`-darwin-arm64`、`-darwin-x64`、`-linux-x64-gnu` 子包。200 列明归属，404 标未见公开记录，限流/断网/鉴权失败标未知；另由发布账号用 `npm org ls axiom` 确认 scope 授权。把选中名称集中写入 `release/names.json` 供 06、11 使用，仓库内先占位，不通过空包抢注。无授权证明用无 scope 备选整族；若备选也冲突或预检不可用，保留本地构建名并禁止外发，报告具体受阻的包，不悄悄改 ABI 或跳过验收。

**验收**：`cargo metadata --no-deps --format-version 1` 显示 `axiom-agent-core`，`cargo test -p axiom-agent-core --lib` 验证八种错误码双向映射、未知值拒绝；`node scripts/names.mjs --check` 打印候选、状态及选用映射，选中名冲突或未知时非零。该联网检查只用于准备和发布门禁。

### WP-01 · 领域类型、线协议和可比对样例

1. 在 `crates/axiom-core/src/{lib,model,config,error,event,traits}.rs` 实现设计 §4 第 116–165 行的 ID newtype、Role、ContentPart、ToolCall、Message、ToolSpec、ChatRequest、StreamChunk、Provider、Tool 和 SessionStore。用 `serde`/`serde_json`、`schemars`、`async-trait`、`futures`、`tokio-util::sync::CancellationToken`，异步 trait 必须能以 `Arc<dyn Trait>` 调用。`Result<T>` 为 `Result<T,AxiomError>` 的别名；示意签名中双参数 Result 写全 `std::result::Result<T,E>`，流元素错误为 `ProviderError`，`SessionStore` 同样加 `#[async_trait]`。补 `RequestId(u64)`；会话、轮次、调用、桥接请求 ID 由 Runtime 分配，正数、各类在实例内不复用，JSON ID 和 seq 限 `1..=9007199254740991`，超界拒绝而非舍入/回绕。ABI 仍为 `uint64_t`。各语言不得自定义第二套事件或错误字典。
2. 冻结线格式：字段名 snake_case，枚举标签 `type`，role 为 `system|user|assistant|tool`，可选字段缺省省略（信封 `turn_id` 例外），空集合为 `[]`。`Message={role,content,tool_calls,tool_call_id?,name?,anthropic_blocks?}`；`ToolCall={id,name,arguments}`，`ToolSpec={name,description,parameters}`，参数声明为有效对象 JSON Schema，调用参数须为 JSON 对象。`ToolOutput` 成功 `{is_error:false,result:<JSON>}`，失败 `{is_error:true,error:{code,message}}`，二者互斥。`Usage={input_tokens,output_tokens}` 为非负累计数；`GenerationParams={temperature?,max_tokens?,extra?:object}`；`ChatRequest={model,messages,tools,params}`。`StreamChunk` 线类型 `text_delta|reasoning_delta` 携 `delta`，`tool_call_delta` 携 `index,id?,name?,arguments_delta`，`usage` 携 `usage`，`finish` 携 `reason:stop|tool_calls|length|other`；为 02 增加仅内部 `AnthropicBlocks(Vec<Value>)`（不进桥接 schema），只在显式保存时写入 assistant 的 `anthropic_blocks`。完整消息与增量不重复拼接。
3. `AxiomError={code,message}`；稳定映射 `invalid_argument=-1, invalid_state=-2, not_found=-3, session_busy=-4, provider_error=-5, cancelled=-6, internal=-7, abi_mismatch=-8`，0 成功，1 仅 poll 超时。`ProviderError` 在相同格式上固定 `code:"provider_error"`，加可选 `status:u16,network:bool,retry_after_ms:u64`，供重试分类；`ToolError` 使用相同错误结构。保留错误码，不复用。未知枚举、畸形 JSON、空标识符、重复声明、非正容量/并发/迭代数、无效 URL/请求头或非有限生成参数在入口报 `invalid_argument`，不启动任务；未注册的 ID 报 `not_found`。读取事件时容忍同版本新增字段。
4. `schema/config.v1.json` 以 `$defs` 收录下列命名输入及上面所有入参/回填类型，以 `RuntimeConfig` 为根。所有层都复用 Rust 的默认值和校验函数，不在绑定复制默认策略。

|类型|字段和缺省|
|---|---|
|`RuntimeConfig`|`worker_threads?`、`event_capacity=4096`、`max_subagent_depth=3`（0 禁用）、`max_concurrent_subagents=4`、`providers=[]`、`retry={max_retries:3,base_delay_ms:250,max_delay_ms:8000}`、`diagnostics=false`。显式 `max_retries=0` 关闭重试|
|`ProviderConfig`|`{id,kind,api_key,base_url?,headers?:object,preserve_thinking?:bool}`；kind 仅冻结表 #8 两值，headers 为字符串映射。密钥和头值只驻留后端，不进 profile、事件、错误或 Debug；`BridgeConfig={id}` 独立注册|
|`SessionConfig`|`{profile,initial_messages?:Message[]}` 导入完整历史，默认空；拒绝未配对的 tool_call_id、重复结果、缺失结果及不合法角色顺序，不能从外部指定父子关系|
|`AgentProfile`|`{provider_id,model,system_prompt:"",params:{},tools?:string[],max_iterations:16,tool_concurrency:1,turn_policy:"reject"}`，缺省 tools 表示全部，`[]` 表示禁用；`TurnInput={text:string}` 拒绝纯空白|
|`SpawnArgs`|`{task:string,profile_overrides?:{system_prompt?,model?,tools?}}`，task 非空；不接收额外 provider、限额或凭据覆盖|

5. `schema/events.v1.json` 固定单事件 `{schema_version:1,seq,session_id,turn_id:u64|null,ts_ms,type,data}`，`ts_ms` 是 Unix 毫秒而非排序依据，另定义 `EventBatch` 数组。按 `type` 联合约束 `data`，完整字典如下，`session.created` 和会话级 diagnostic 无 turn 时用 null。

|type|data|
|---|---|
|`session.created`|`session_id,parent_session_id?,profile`|
|`turn.started` / `iteration.started`|`turn_id` / `turn_id,iteration`（从 1 起）|
|`text.delta` / `reasoning.delta` / `message.completed`|`delta` / `delta` / `message`（完整 assistant）|
|`tool.invocation_requested`|`invocation_id,tool_call_id,tool_name,arguments`，只发给需要宿主执行的调用|
|`tool.completed`|`invocation_id,tool_call_id` 加展开的 ToolOutput；取消用 `is_error:true,error.code:"cancelled"`，不发第二种工具终态|
|`provider.request` / `provider.retry`|`request_id,provider_id,request`（仅桥接） / `attempt,delay_ms,error`（attempt 为第几次重试，从 1 起）|
|`turn.completed` / `turn.failed` / `turn.cancelled`|`reason:complete\\|max_iterations,final_message,usage` / `error` / `turn_id`|
|`subagent.started` / `subagent.finished`|`parent_session_id,child_session_id,invocation_id,status`，开始 `running`，结束 `completed\\|failed\\|cancelled`|
|`diagnostic`|`level,target,message,fields`，仅脱敏元数据|

6. 在 `crates/axiom-core/examples/export_schema.rs` 用同一类型生成 JSON Schema 2020-12，稳定排序，`--check` 比对仓库文件。建立 `tests/contracts/`，用有效的输入、桥接 chunks、回填、预期事件数组和导出历史定义 `text.json`、`tool.json`、`tool-error.json`、`cancel.json`、`subagent.json`；每份统一 `{runtime,session,input,tools,steps,expected_events,expected_messages}`，`steps` 为按事件驱动的 `{on,actions}`，action 仅 `emit,complete,resolve,cancel,subscribe`，ID 取触发事件，子流单独断言。逐会话比对，规范化仅替换时间戳及动态 ID 为首次出现次序的别名，保留引用关系、seq、载荷、分批后的原顺序；不得用实际输出自动覆盖期望。所有包共用这些向量。

   向量以 `runtime={}`、桥 ID `script` 为共同起点，所有驱动先注册桥再建会话。`on={session:"root"或子别名,type,occurrence}` 按会话内同类事件第几次出现触发；`actions` 为 `{op,value}` 数组，value 依次对应 chunk、ProviderError 或 null、ToolOutput、null、子别名。`expected_events`、`expected_messages` 均以会话别名为键。`text.json` 返回单段「你好」；`tool.json` 和 `cancel.json` 见末节；`tool-error.json` 将回填换为 `invalid_argument`，模型第二次回复「参数错误」；`subagent.json` 由父请求派发 task「回显 AxIom」、子复用工具闭环、父再返回「AxIom」。规范化固定 `ts_ms=0`，各 ID 种类从 1 顺序映射；会话 ID 按根、子创建顺序分配，原始 `tool_call_id` 不改。

**验收**：`cargo run -p axiom-agent-core --example export_schema` 生成两个文件；`cargo run -p axiom-agent-core --example export_schema -- --check` 无差异；`cargo test -p axiom-agent-core --test contracts` 用 `jsonschema` 校验每份样例和所有事件变体、配置缺省与序列化往返。拒绝 image、非法回填、错误 data、无效历史和越界 ID；断言 WP-08/09 字段已存在，所有错误数字唯一。

## B｜从云端字节流到可取消的会话

### WP-02 · 流式客户端和统一重试策略

1. `crates/axiom-providers/src/{lib,http,sse,openai,anthropic,retry}.rs` 新建 `OpenAiCompatible`、`Anthropic` 两个 `Provider` 实现，`pub fn build_provider(config: ProviderConfig) -> Result<Arc<dyn Provider>>` 按 kind 构造，复用 `reqwest::Client`（rustls、webpki 根、json、stream）。默认 base URL 分别为 `https://api.openai.com/v1` 和 `https://api.anthropic.com/v1`，去尾斜杠再附加路径，保留网关前缀；支持自定义 headers，禁止覆盖认证和内容类型，`params.extra` 不得覆盖 model/messages/system/tools/stream 等已经构造的键。认证分别用 Bearer 与 `x-api-key` + `anthropic-version: 2023-06-01`。不把响应原文、URL 查询串或请求头拼入错误。发送、读流、退避均与取消 token 竞争，取消时 drop 流，不再发请求。
2. 增量 SSE 解码跨任意字节边界，按空行结束帧，处理 CRLF、注释、多个 data 行、半个 UTF-8 字符、一次多帧；先拼字节再解码，忽略心跳和未知非错误事件。畸形已知帧、出错事件、工具块未闭合、未完成即断流返回 `provider_error`，不得把截断结果当成功。只在读完供应商结束标记后发唯一 `Finish`，先发最终 `Usage`，不能见到 stop reason 就提前停。
3. [OpenAI Chat Completions](https://platform.openai.com/docs/api-reference/chat-streaming) 用 `POST /chat/completions`、`stream:true`、`stream_options.include_usage:true`，单 choice。按 role 映射 function tool_calls/工具结果；读 `choices[0].delta.content`、兼容 `reasoning_content`、`tool_calls[index].{id,function.name,function.arguments}`，保留分片，处理空 choices 的末尾 usage 和 `[DONE]`。`prompt_tokens/completion_tokens` 映射输入/输出。`finish_reason` 的 stop/tool_calls/length 对应同名枚举，其余 other。
4. [Anthropic Messages](https://platform.claude.com/docs/en/build-with-claude/streaming) 用 `POST /messages`、`stream:true`、`max_tokens` 缺省 4096；system 提至顶层，工具为 `input_schema`，assistant 调用为 `tool_use`，相邻 tool 结果合成 user 下 `tool_result` 并保留 `is_error`。解析 `message_start`、按 index 聚合 `content_block_start/delta/stop` 中 text、thinking、signature 与 `input_json_delta.partial_json`，`message_delta` 更新累计 usage 和原因，`message_stop` 收尾；end_turn/tool_use/max_tokens 映射 stop/tool_calls/length。显式保留时保存完整原生 content 块顺序（含签名及 redacted_thinking），下次请求原样发送一次，不再叠加重建的文本/工具；其他 Provider 不发送这些块。默认不存 reasoning，不允许要求签名续传的 thinking 请求在未开启保留时静默发出。
5. 将可重用决策写为 `RetryPolicy::delay(&self, error: &ProviderError, retry_no: u32, jitter: f64) -> Option<Duration>`，`retry_no` 从 1 起；只有冻结表 #9 的错误且未超次数才给出延时。上限 `min(max_delay_ms, base_delay_ms × 2^(retry_no-1))`，饱和算术，乘 `[0,1)` 均匀随机量后向下取整，若有合法 Retry-After 则至少等该值。**仅 03 循环执行重试**，客户端不叠加重试。每次失败未交付首个 chunk 才可重新开流，桥接共用此规则。

   为避免跨 crate 给外部类型添加固有方法，配置类型 `RetryConfig` 属于 core，`RetryPolicy` 属于 providers，`impl From<RetryConfig> for RetryPolicy`。`ToolContext` 在 01 直接按 03d 定义。01 的 `GenerationParams.max_tokens` 为正 `u32`，`temperature` 为非负有限 `f64`，缺省两者均省略；`params.extra` 缺省空对象。

**验收**：`cargo test -p axiom-agent-providers --test streaming --test retry`。在 `crates/axiom-providers/tests/fixtures/` 固化脱敏的真实协议 SSE 样本（取自供应商公开示例并保留来源，不依赖账号）与打断/错误变体；通过纯字节流和本机随机端口测试 HTTP 适配。整包、逐字节、混合分片输出等价；覆盖并行交错工具、签名回传、空结果、末尾 usage、401 不重试、429/503/连接错误重试边界、Retry-After、取消时服务器停止收到后续请求；时钟与 jitter 注入固定值，不用实等。

### WP-03 · Runtime、Session、Turn 与工具闭环

**03a 运行时和控制面。** `crates/axiom-runtime/src/{lib,runtime,session,store}.rs` 创建可克隆的 `Runtime` 外壳与 `Arc` 内部状态。专用管理线程拥有 Tokio 多线程池，开启 I/O 和计时器，外部只持 Handle；不占用宿主 executor，不在异步上下文 drop 阻塞式 Runtime。短临界区只做 ID 分配、查表、保留活动位和快照，不跨 await/宿主代码持锁。公共入口如下（`&self` 方法统一省略接收者，`Result` 用 01）：

```rust
Runtime::new(config: RuntimeConfig) -> Result<Runtime>
Runtime::register_provider(provider: Arc<dyn Provider>) -> Result<()>
Runtime::register_tool(tool: Arc<dyn Tool>) -> Result<()>
Runtime::register_host_tool(spec: ToolSpec) -> Result<()>
Runtime::unregister_tool(name: &str) -> Result<()>
Runtime::create_session(config: SessionConfig) -> Result<SessionId>
Runtime::session(id: SessionId) -> Result<Session>
Runtime::list_sessions() -> Vec<SessionId>
Runtime::delete_session(id: SessionId) -> Result<()>
Runtime::complete_tool(id: InvocationId, output: ToolOutput) -> Result<()>
Runtime::shutdown() -> Result<()>
Session::submit(input: TurnInput) -> Result<TurnId>
Session::cancel(id: TurnId) -> Result<()>
Session::subscribe(after_seq: u64) -> Result<EventStream>
Session::export_messages() -> Vec<Message>
EventStream::next_batch(&mut self) -> Result<Vec<Event>> // async
EventStream::poll(&mut self, timeout: Duration) -> Result<Option<Vec<Event>>>
```

`create_session` 校验 Provider、建内存历史和首事件，list 升序。`submit` 原子占位后立即返回；默认忙拒绝且不产生事件，FIFO 依次启用，不并发修改同一历史；排队中取消标记原位置，到位只发一次 `turn.cancelled`。不同会话独立。活动或排队时 delete 返回 `session_busy`；空闲删除移出表并关闭流；已删 Session 引用不可再 submit。`shutdown` 幂等，停止接单、取消全树、唤醒流/背压等待并由管理线程回收；显式销毁不要求无消费者时仍交付终态，宿主要完整记录须先 cancel 并排空至终态再关闭。正常运行期间所有已接受 Turn 各有且只有一个终态。

**03b 有界事件与游标。** 在 `event_bus.rs` 用每会话一把短锁、`VecDeque<Arc<Event>>` 与异步通知/同步条件变量实现同一个队列，容量含已读可重放尾部。首事件 seq=1，写入时才取号；满时只回收已被当前游标确认的最老事件，不覆盖未读，未订阅时同样背压。`after_seq=0` 从第一条开始；重订阅接受 `[最老保留序号−1, 已交付高水位]`，空初始为 `[0,0]`，过旧报 `invalid_state`，跳过未读报 `invalid_argument`。重放时保护当前游标尚未重读的事件；第二消费者报 `invalid_state`。一次返回首批可用的最多 64 条，不等凑满，成功交付才推进游标；超时 `None` 不推进，0 为非阻塞。释放流仅释放消费权，保留未读；删除/关机唤醒并报 `invalid_state`。避免订阅和检查条件间丢失唤醒。控制面不经事件队列：取消立即中断生产和等待回填；已入队事件保留，待发取消收尾按背压顺序交付，等待空间不能占住会话锁。

**03c 迭代与历史。** `turn.rs`、`iteration.rs` 采用单会话串行驱动。`turn.started → iteration.started → [provider.retry 或流式 delta]* → message.completed → [工具阶段 → 下一 iteration.started]* → 唯一终态`。每轮只加一次 user 输入；每次构造请求用系统提示、扩展上下文、已提交历史和本轮暂存消息，不把临时提示写进历史。按 index 拼接调用的 id/name/arguments 字符串，终帧时解析一次，空参数视为 `{}`；缺失/重复调用 ID 或参数不是合法 JSON 对象时以 `provider_error` 失败，绝不执行半个调用。每 iteration 的 usage 按最后一次累计快照取值，未报告计 0，Turn 跨 iteration 求和。02 判定能重试才先发 `provider.retry` 再可取消 sleep，重试不增加 iteration；耗尽、部分输出后失败或无 Finish 只发 `turn.failed`。

`message.completed` 表示拼装完成而非已落库。无调用时 `reason=complete`；有调用先执行并补齐结果，若已是最后允许的 iteration 则 `reason=max_iterations`，不再请求。两者 `final_message` 均为最后一条 assistant。成功时将整轮 user、assistant、tool 序列一次原子 `SessionStore::append`，成功后更新导出快照再发 `turn.completed`；失败或取消丢弃本轮暂存，避免孤立工具历史，已发生的宿主副作用不能回滚。进入提交阶段前在锁内决定取消与提交的胜者；提交已开始取消返回 `invalid_state`，存储失败转 `turn.failed`。默认 `MemorySessionStore` 按 ID 隔离，导入、导出、后续请求共用同一份已提交历史，09 注入其他实现。

**03d 工具与取消。** `tool.rs`、`invocation.rs` 维护按名注册表，重复名拒绝、未命中注销 `not_found`。注册时编译参数 Schema；每轮按 profile 快照，调用时复验，未授权名字、参数不合 Schema、工具返回错误均变为失败 ToolOutput 供模型纠正，不执行未授权函数。`ToolContext={session_id,turn_id,invocation_id,tool_call_id,cancel}`；按调用顺序分配 ID、在并发窗口内启动，Rust Tool 直接 await；`HostTool` 先登记一次性发送端再发布请求，宿主即使无 handler 也须回填 `not_found`。结果到达即发 `tool.completed`，按原 index 填入历史，tool 消息的 Text 是序列化 ToolOutput，`tool_call_id` 对应原始 ID。迟到、重复、跨错误 ID 的回填找不到活跃项即 `not_found`，不触发事件或改历史。

取消命中活动 Turn 时以 token 中断流、退避、工具、桥接和子任务；未完成调用逐个撤销并发取消型 `tool.completed`，最后 `turn.cancelled`。未匹配 turn 返回 `not_found`；一个状态机裁决取消/回填/结束竞争，已完成项不重发。异步任务 panic 由监督者清理待决表并转 `turn.failed/internal`，不能遗留 busy。正常释放活动位和启动下一轮与终态入队有序，收到终态后可立即重提。

**验收**：在 `crates/axiom-runtime/tests/` 增加 `support/` 的脚本化 `MockProvider`、Rust 工具、可控屏障和虚拟时钟，仅测试依赖。执行 `cargo test -p axiom-agent-runtime --test sessions --test events --test turns --test tools`：

- `sessions`：并发提交只有一项成功，FIFO 的 A/B/C 取消 B 后 A、C 顺序执行；跨会话并行、删除冲突、无消费者关机、宿主已有 Tokio 时创建/销毁均不阻塞。
- `events`：容量 2 时第三条等待读取，取消控制可达，恢复拉取后序号无缺口且终态唯一；覆盖默认 4096、65 条分成 64+1、0 超时、关闭重订、过期/超前游标、双订阅拒绝。
- `turns`：纯文本、推理不入历史、两轮 usage 聚合、`max_iterations=1`、首块前 3 次失败第 4 次成功、持续失败共 4 次、首块后断流无重试、退避中取消、panic 后重新提交。
- `tools`：单个、多调用交错分片、并发度 2 逆序回填但历史原序、未知工具、非法 Schema/JSON、等待时取消和迟到回填。所有等待以有限超时判死锁，不靠固定休眠排序。

## C｜扩展、自调用与宿主可观测性

### WP-09 · 扩展顺序、存储和 Provider 桥

1. 在 01 的 `traits.rs` 定义以下 `Send + Sync` 的 `#[async_trait]` 契约，与 03 一起使用的 `ToolContext` 仍放 core。`TurnContext` 含 session_id、turn_id、cancel，`IterationContext` 含 turn 和 iteration。`crates/axiom-runtime/src/extensions.rs` 给 `Runtime` 添加 `register_prompt_source`、`register_turn_hook`、`register_tool_provider`，各接收 `Arc<dyn 对应trait>` 并返回 `Result<()>`，按注册顺序在下一 Turn 开始时快照。所有扩展 await 接受取消，错误按下列阶段传播。

```rust
PromptSource::contribute(&self, ctx: &TurnContext) -> Result<Vec<Message>>
ToolProvider::tools(&self, ctx: &TurnContext) -> Result<Vec<Arc<dyn Tool>>>
TurnHook::before_iteration(&self, ctx: &IterationContext, req: &mut ChatRequest) -> Result<()>
TurnHook::on_tool_call(&self, ctx: &ToolContext, call: &mut ToolCall) -> Result<Option<ToolOutput>>
TurnHook::after_iteration(&self, ctx: &IterationContext, messages: &[Message]) -> Result<()>
```

每轮先贡献一次 system/user 临时片段（system 在 profile 后，user 在当轮输入前），再合并静态和动态工具、检查重名、应用 profile 过滤；重名或不合法片段使该轮失败。每 iteration 构造请求后按序执行 before，重验参数与允许工具集，重试复用同一请求。on_tool_call 允许改参数，保留原 id/name，改后重新校验；首个 `Some` 短路后续处理并发 `tool.completed`，不请求宿主。工具阶段后、决定下一步前执行 after，传该次 assistant 及有序结果。扩展自身 Err 终止 Turn，按 03 清理，不产生半套历史；普通失败 ToolOutput 仍可继续迭代。

2. 在 `store.rs` 接入 `Runtime::with_store(config: RuntimeConfig, store: Arc<dyn SessionStore>) -> Result<Runtime>`；增设异步 `Runtime::restore_session(&self,id:SessionId,profile:AgentProfile) -> Result<SessionId>` 和 `Runtime::delete_session_async(&self,id:SessionId) -> Result<()>`，在内部池执行 I/O。宿主负责保存 ID 与 profile，启动时先恢复再新建；保留 ID 并推进分配高水位，重复恢复拒绝。`load` 成功后按 01 校验并一次注册，空历史有效，失败释放预留不暴露残缺会话。自定义 store 新建时无 I/O，导入的 `initial_messages` 随首次成功 append 一起写且只写一次；已恢复的不重写。自定义 store 的同步 delete 返回 `invalid_state` 并提示异步入口；异步 delete 独占空闲会话，存储成功才移除，失败恢复可用。ABI 及 JS 不传 trait，用 create 时 `initial_messages` 与 export 往返。无内置数据库。
3. `bridge.rs` 用 runtime 内部 `ProviderEntry` 区分原生 `Arc<dyn Provider>` 与桥接 ID；在持有会话上下文的请求入口创建桥接流，不向 core 的 Provider 签名塞入会话句柄。提供 `register_provider_bridge(config: BridgeConfig)`、`provider_emit(id: RequestId,chunk: StreamChunk)`、`provider_complete(id: RequestId,error: Option<ProviderError>)`，均为 Runtime 的 `&self -> Result<()>`。检查重名，先登记请求再发 `provider.request`。每次尝试新 ID，各自有界通道（容量取 event_capacity）；非阻塞 emit 满时返回 `invalid_state`、消息 `provider_queue_full`，宿主异步让出并重送原块，不能丢弃或忙等。结束信号独立于数据容量，先排完已接收块再结算。`finish` 暂存至 `complete(null)` 才交付，缺少 finish 的成功结束视作协议失败；错误完成按 02 分类。finish 后不再接收块；完成/取消撤销 ID，迟到回填 `not_found`。宿主按 turn 终态停止对应生产任务，切勿在拉流任务里同步等长流生产结束。

**验收**：`cargo test -p axiom-agent-runtime --test extensions --test store --test bridge --test contracts`。断言临时提示只贡献一次且不持久化、hook 顺序及短路、动态工具冲突、失败与取消；导入→追加→新实例恢复→继续对话→删除及存储失败；桥接正常、满队列恢复、取消、重复回填、429 更换 ID、半流失败。`contracts` 先运行 01 向量中除 subagent 外的四个场景，08 加入第五个；对照完整规范化事件和历史。

### WP-08 · 内置子 Agent 工具

1. 在 `crates/axiom-runtime/src/subagent.rs` 将 `axiom_spawn_subagent` 按 01 `SpawnArgs` 注册成普通 Rust Tool，弱引用 Runtime，支持过滤、注销后替换和包装。根深度 0；检查深度，再对 Runtime 共享信号量 `try_acquire_owned`，超限立即返回失败 ToolOutput（`invalid_state`，分别为 `subagent_depth_limit`、`subagent_concurrency_limit`），不排队占住祖先许可，不创建伪子会话。覆盖只允许更改提示、模型和缩小父级可用工具集，扩大权限返回 `invalid_argument`。
2. 复用 03 创建独立 Session，继承 Provider、注册表和有效 profile，不复制父历史。先登记 child 和自己的 `session.created`，父 `subagent.started` 入队后再提交 task；父通过内部一次性结果通道等待，不抢子事件游标。每个子流独立从 1 编号。正常结束将最后 assistant 文本按顺序拼接成 JSON 字符串结果；失败、取消、达到迭代上限而无最终答复均产生失败工具结果。父依次发 `subagent.finished`、`tool.completed`，父用量不重复计子用量。父取消向下级联，子取消不反向取消父；等待子任务收尾时父流仍可被拉取。所有路径释放许可并配对起止；完成的子会话留给宿主导出和显式删除。
3. 复用 03/09 处理子会话的宿主工具和桥接。每个宿主示例在父 `started` 后另起消费任务，`subscribe(child,0)`，消费至子终态再关游标；不在父流处理函数内等待子任务完成。子流未消费时按冻结表 #11 背压，不默认旁路。

**验收**：`cargo test -p axiom-agent-runtime --test subagent --test contracts`。深度 3 允许、第 4 层立即失败；屏障保持 4 个活跃子任务，第 5 个失败、释放后可再启动。覆盖替换/禁用、越权覆盖、父子历史隔离、子宿主工具回填、桥接、失败、级联取消、父流无子 delta、子流容量 2 暂停后主动订阅恢复；五份向量全部匹配。

### WP-10 · 结构化观测

1. 在 `crates/axiom-core/src/telemetry.rs` 统一目标 `axiom` 和字段白名单，03/02 分别用 `tracing` 的异步 instrument 串起 `axiom.session → axiom.turn → axiom.iteration → axiom.provider / axiom.tool`，子会话关联父 invocation。字段限 ID、iteration、provider_id、model、attempt、耗时、用量、status、错误码；不记录输入、生成内容、工具实参/结果、签名、密钥、headers。库不安装全局 subscriber，不跨 await 持进入 span 的 guard。
2. `crates/axiom-runtime/src/telemetry.rs` 提供 `LogRecord{level,target,message,fields}`，`Runtime::set_log_sink(&self,sink:Option<Arc<dyn Fn(&LogRecord)+Send+Sync>>)`；结构化生命周期记录同时交给 tracing 与已启用的 sink。`diagnostics=true` 时仅将有会话归属的非致命警告写入该会话事件流，不对 diagnostic 本身递归记录。04 将 sink 适配为唯一允许的 C 日志回调。`docs/observability.md` 将上述 span 层级、ID、用量、耗时、错误状态逐个映射到宿主 OTel，提供宿主接入示例，不链接 exporter。

**验收**：`cargo test -p axiom-agent-runtime --test telemetry` 用捕获层断言 span 父子、重试和调用 ID、并发隔离、启停 sink、diagnostic 开关。输入头、提示和工具结果放置唯一哨兵字符串，日志和 diagnostic 中均不得出现；关闭观测不改变 01 事件快照。C 回调验收随 04。

## D｜三条宿主入口

**共同约束**：各层只转换类型、生命周期和线程，不重写循环。所有宿主示例默认使用 09 的桥接协议驱动 01 的 `tool.json`，另支持 `subagent.json`；03–09 的错误按原 code 传播。工具和桥接处理与事件泵解耦，保留异步背压；退订、窗口关闭、异常退出都取消在途任务及释放游标。每个宿主示例是最小可运行接线，不交付 UI 组件。

### WP-04 · 稳定 C ABI 与真实 C 消费者

1. 在 `crates/axiom-capi/` 设 `[lib] name="axiom"`，`crate-type=["cdylib","staticlib","rlib"]`，rlib 仅供 Rust 测试。`src/{lib,handles,errors,json,logging}.rs` 集中所有原始指针和 unsafe。用 cbindgen 从导出生成 `include/axiom/axiom.h`，加入 C++ `extern "C"`、`AXIOM_API` 与 Windows 动静态宏、两个 opaque 句柄和 01 错误常量。逐字遵循设计 §5.2 第 239–272 行的参数顺序、类型及返回值，按下表接线，绝不导出 Rust 布局：

|`axiom_` 后缀|行为|
|---|---|
|`abi_version, version, last_error`|返回 1、构建时 workspace semver 静态串、当前线程最近错误的 UTF-8 JSON `{code,message}`，错误串有效至同线程下次非查询调用。创建失败允许 `last_error(NULL)`|
|`runtime_create, runtime_shutdown, runtime_free`|解析 RuntimeConfig，建/停/销毁，释放前关闭流，未显式停则 free 发起关闭；free 后不得再用|
|`session_create, session_delete, session_list, session_subscribe, session_submit, session_cancel, session_export_messages`|直接用 03，list 输出 ID 数组，export 输出 Message 数组，subscribe 接 after_seq|
|`stream_poll, stream_close`|poll 返回 0 + JSON 数组，超时 1 + NULL，失败负值；每流只允许一个进行中的 poll，close 释放游标|
|`tool_register, tool_unregister, tool_complete`|ToolSpec→HostTool、按 UTF-8 名称注销、按 invocation_id 解析 ToolOutput|
|`provider_register_bridge, provider_emit, provider_complete`|09 的 BridgeConfig、StreamChunk、可空 ProviderError；NULL 代表成功完成|
|`string_free, events_free`|list/export 结果用前者，poll 批次用后者；version 和 last_error 为借用，不 free|

2. 补齐 §5.3 唯一日志例外：`typedef void (*axiom_log_callback_t)(int32_t level,const char* target,const char* message,const char* fields_json);` 和 `int32_t axiom_set_log_callback(axiom_runtime_t*,axiom_log_callback_t);`。按 Runtime 注册/替换，NULL 注销。级别 trace/debug/info/warn/error = 0/1/2/3/4；借用串只在回调期间有效，任意后台线程触发，不持内部状态锁，不允许回调阻塞、重入或异常跨边界。注销完成后不得再使用旧指针；宿主在卸载前于工作线程完成注销并等在途回调退出。无工具或 Provider 函数指针。
3. 每个导出入口统一 `catch_unwind`，panic 写 TLS `internal`，返回相应负码/NULL/无值，版本整数异常返回 0。先重置合法 out 为 0/NULL，再校验必需指针、NUL 结尾 UTF-8、JSON 与 Schema；NULL free 安全，非空指针必须有效且成对释放一次。句柄共享内部 Arc，非销毁调用可跨线程；宿主序列化 close/free 与该指针上的所有调用，不允许与进行中的 poll 竞态释放。shutdown 可在另一线程唤醒 poll，等待 poll 退出再 close。`crates/axiom-capi/ABI.md` 固化上述契约、消费顺序、恢复范围、错误码与兼容规则。
4. `build.rs` 只对 cdylib 发 Linux SONAME 和 macOS install_name 链接参数；根 `CMakeLists.txt` 定义 `AXIOM_BUILD_QT` 默认 OFF、`AXIOM_BUILD_TESTS` 默认 ON，创建 `AxIom::shared`、`AxIom::static`，由 CMake 调 Cargo release 构建/暂存。Windows 将实际 cdylib 导入库复制为 `axiom.lib`、静态库另存 `axiom_static.lib`，分路径避免覆盖；Linux 保留 `.so → .so.1 → .so.<semver>` 链接并放置 `.a`；macOS 放 dylib 与 `.a`。静态链接通过 `cargo rustc -p axiom-agent-capi --release -- --print native-static-libs` 获取各目标平台原生依赖，按顺序写入目标的链接接口。

   `build.rs` 使用 [Cargo 的 cdylib 专属链接参数](https://doc.rust-lang.org/cargo/reference/build-scripts.html#rustc-link-arg-cdylib)，不要在构建脚本里改写源码头文件。把 `cbindgen` 作为 04 起的构建前置，配置 `crates/axiom-capi/cbindgen.toml`，从根运行 `cbindgen --config crates/axiom-capi/cbindgen.toml --crate axiom-agent-capi --output include/axiom/axiom.h`，CI 改输出到临时路径并逐字节比对。

**验收**：`cargo test -p axiom-agent-capi --test ffi`（TLS 隔离、空指针、无效 UTF-8、非法 JSON、panic 注入、超时、关闭唤醒、回填竞态、日志启停）。`tests/c/smoke.c` 用 C11 和测试专用 cJSON 解析真实返回数组；cJSON 用 CMake 找本地安装包，预装后不联网。执行：

```sh
cmake -S . -B build/c -G Ninja -DCMAKE_BUILD_TYPE=Release -DAXIOM_BUILD_QT=OFF
cmake --build build/c
ctest --test-dir build/c -R '^c_' --no-tests=error --output-on-failure
```

`c_shared`、`c_static` 都须走通「版本检查 → create → 注册桥和工具 → 建会话/订阅 → submit → poll → emit/complete → tool_complete → 第二次请求 → turn.completed → export → 配对 free」，验证非 ASCII 结果、无重复终态和超时空指针；用 release 下仍生效的断言。CMake 为测试进程配置正确的 DLL 目录/rpath。

### WP-06 · Node、TypeScript 与 Electron

1. 在 `bindings/axiom-napi/` 同置 Cargo 包、npm 包与 `src/lib.rs`、`ts/index.ts`、`ts/electron.ts`，用 napi-rs、`@napi-rs/cli` 生成 `.node` 和声明，直接静态依赖 runtime，不加载 C 库、不来回 stringify。共享 serde 类型转 JS 值，ID 为安全整数 number，拒绝非整数及溢出。导出 `new AgentRuntime(config)`，方法 `createSession(config),listSessions(),deleteSession(id),registerTool(spec,handler),unregisterTool(name),registerProviderBridge(config),providerEmit(id,chunk),providerComplete(id,error?),completeTool(id,output),shutdown()`；Session 包装 `id,submit(input),cancel(turnId),events(afterSeq=0),exportMessages()`，Runtime 的 `session(id)` 可打开子会话。耗时操作返回 Promise，原生错误映射 `Error` 加 `code`。
2. `events()` 为 `AsyncIterable<Event>`，一次只允许一个 `next` 在途，从 `next_batch` 按需取 ≤64 条，缓存耗尽才再拉取；用有界 `ThreadsafeFunction` 在 JS 线程交付批次，不开无限推送队列。`return()`/异常/shutdown 释放流与 JS 引用。`registerTool` 绑定异步 `(args,ctx)=>Promise<unknown>`，收到请求只分派一次，成功转 ToolOutput，抛错转脱敏失败；未注册 handler 的手动回填路径用 `registerHostTool(spec)`。结束后失效调用不再次完成。
3. `package.json` 的 `build` 运行 napi release 平台构建并编译 TS，`test` 用 `node --test` 跑绑定契约，`pack:platform` 按 `release/names.json` 组装四个限定 os/cpu/libc 的同版本 optionalDependencies 与对应二进制目录；加载失败列出平台与缺失包。导出 `.`、`./electron`。`examples/electron/` 只在 main 加载原生模块、管理工具与会话，preload 用 `contextBridge` 暴露 submit/cancel/订阅和解绑，开启 sandbox 与 contextIsolation，禁用 nodeIntegration，仅转发所属窗口事件，渲染端既没有凭据也不能任意调用 IPC。窗口销毁/退出撤销监听并关闭；打包将 `.node` 排除在 asar 外。

**验收**：首次创建清单时用 `npm install` 形成各包锁文件，交接后执行：

```sh
npm --prefix bindings/axiom-napi ci
npm --prefix bindings/axiom-napi run build
npm --prefix bindings/axiom-napi test
npm --prefix bindings/axiom-napi run pack:platform
npm --prefix examples/electron ci
npm --prefix examples/electron run smoke
```

验证五份向量、JS handler 成功/抛错、慢消费者、迭代器提前结束、取消及退出不挂进程。Electron `smoke` 在真实隐藏窗口从 renderer 发起请求、收到结果并退出 0；Linux 桌面缺失时最后一条用 `xvfb-run -a` 前缀。仅 main 可加载 addon，平台包能从独立临时目录安装加载。

### WP-07 · Tauri v2 嵌入

1. `crates/axiom-tauri/src/{lib,state,commands}.rs` 直接依赖 runtime，`tauri` feature 开启可选 Tauri v2 依赖，缺省不引入 WebView。`AgentState::new(runtime: Runtime)` 保存 Runtime、每会话所属窗口与流任务取消句柄。示例 `examples/tauri/src-tauri/src/lib.rs` 用 `.manage(state)`、`tauri::generate_handler!` 注册下表 `#[tauri::command]`；`main.rs` 仅调用 run。返回 `Result<T,AxiomError>`，异步参数用拥有所有权的类型；模型密钥、Provider 和 Rust 工具在后端构造，不能由前端指定任意配置或读取凭据。

|命令与参数（Rust）|结果|
|---|---|
|`axiom_create(config: SessionConfig)`、`axiom_submit(session_id: u64,input: TurnInput)`|会话 ID、轮次 ID|
|`axiom_subscribe(session_id: u64,after_seq: u64,on_event: Channel<Vec<Event>>)`、`axiom_unsubscribe(session_id: u64)`|启动/停止单消费者任务，立即返回 `()`|
|`axiom_cancel(session_id: u64,turn_id: u64)`、`axiom_complete_tool(invocation_id: u64,output: ToolOutput)`|核对窗口和活动调用归属后返回 `()`|
|`axiom_export_messages(session_id: u64)`、`axiom_delete(session_id: u64)`|Message 数组、`()`|

2. 后端用内部 `next_batch().await`，禁止嵌套 `block_on`。Tauri `Channel` 发按序批次，发送失败/窗口销毁停止对应任务并撤销待决调用；子会话绑定到同一窗口。前端从 `@tauri-apps/api/core` 导入 `invoke,Channel`，先安装回调再订阅，参数 camelCase，载荷字段仍按 01。Rust 工具通过 `register_tool` 的异步闭包适配器，前端工具用 `register_host_tool`→事件→`axiom_complete_tool`。`src-tauri/capabilities/default.json` 只授予示例 `main` 必需的 `core:default`，命令另在后端检查来源。`tauri.conf.json` 指向已构建的本地前端，示例开启 tauri feature。
3. 无密钥示例的桥接处理由后端消费任务在转发时异步分派，不额外订阅流。演示 Rust 工具与前端工具各一次；`smoke` 构建前端、启动真实 WebView、由前端串行验证普通闭环及子流，在验证成功后向示例专用退出命令报告，失败/超时返回非零，命令不进入库。

**验收**：安装 Tauri v2 桌面构建前置（Windows WebView2/MSVC、macOS Xcode CLI、Linux WebKitGTK 4.1/GTK3 与 Xvfb）。`cargo test -p axiom-agent-tauri --features tauri --test commands` 验证窗口隔离、重复订阅、取消后回填失效、断开后重新订阅；`npm --prefix examples/tauri ci` 和 `npm --prefix examples/tauri run smoke` 验证前后端事件、命令、两类工具与无阻塞退出，Linux 无显示用 `xvfb-run -a` 启动。不能以纯后端单测替代实际 IPC 验收。

## E｜原生 SDK、全链路验收与独立分发

### WP-05 · C++ RAII、Qt6 Core 与 CMake 消费

1. `include/axiom/axiom.hpp` 提供 C++17 `axiom::Runtime`、`Session`、`EventStream`。Runtime、EventStream 只移动不可复制；Session 持共享运行时所有权与 ID，析构不自动删除服务端会话；Stream 先 close 再释放运行时所有权。工厂 `Runtime::create(const std::string&)` 先检查 ABI=1，不匹配返回 `abi_mismatch`；所有 04 操作去掉 `axiom_` 前缀映射到对应对象，状态用 `Result<T>{int32_t code,std::string error,std::optional<T> value}`，无值操作用 `Result<void>` 特化，超时 code=1 无 value。返回 JSON 复制进 `std::string` 前先用正确 deleter 的 RAII 包装，失败立即复制 TLS 错误；不抛跨语言异常，不要求宿主 JSON 库。
2. `bindings/axiom-qt/` 建 `AxiomClient : QObject`，只依赖 Qt6 Core 和上面的 C++ 封装。`subscribe(quint64 session,quint64 afterSeq=0)` 为每流创建工作 `QThread`，以 250ms poll，解析批次后 `Qt::QueuedConnection` 按序送 `event(const QJsonObject&)` 与 `toolRequested(quint64 invocation,const QString& name,const QJsonObject& args)`。每流最多一个未消费转发批次，GUI 收到后再通知下一批。`registerHandler(const QString&,std::function<QJsonValue(const QJsonObject&)>)` 的处理器在专属 `QThreadPool` 运行，结果包装为 ToolOutput 后调用线程安全 `completeTool(quint64,const QJsonObject&)`；未注册才发手动工具信号，防双回填。GUI 线程不 join、不做工具计算；关停请求中断，poll 线程退出循环自行 close，后台等待工作池退出再释放运行时，以 `closed()` 通知宿主。`examples/qt/` 用 `QCoreApplication`、定时器与真实事件循环演示注册、流式输出、回填和取消。
3. 扩展 04 的 CMake，`cmake/AxIomConfig.cmake.in` 及版本文件支持 `find_package(AxIom CONFIG REQUIRED)`；默认 `AxIom::cpp` 链接 shared，另提供 `AxIom::cpp_static` 链接 static。启用 `AXIOM_BUILD_QT=ON` 时打开 AUTOMOC，安装 Qt 适配器头和源，消费方请求 `COMPONENTS Qt` 时才 `find_dependency(Qt6 COMPONENTS Core)`、以该宿主 Qt 构建 `AxIom::qt`，避免绑死 Qt 版本或要求普通 C++ 消费者安装 Qt。安装到 `include/axiom/`、`bin/`、`lib/`、`lib/cmake/AxIom/`，目标都相对安装前缀可重定位，Windows 导入库和运行时 DLL 分列。

**验收**：预装 Qt6 Core 开发套件、测试用 cJSON，配置 `CMAKE_PREFIX_PATH` 指向其安装前缀。`tests/cpp/` 驱动 01 的五场景并把逐会话原始事件和导出历史写入 `build/sdk/parity/cpp/`，JSON 解析只用于测试；`tests/consumer/` 是不引用源码树的独立 CMake 消费工程。

```sh
cmake -S . -B build/sdk -G Ninja -DCMAKE_BUILD_TYPE=Release -DAXIOM_BUILD_QT=ON
cmake --build build/sdk
ctest --test-dir build/sdk -R '^(cpp_|qt_)' --no-tests=error --output-on-failure
cmake --install build/sdk --prefix build/install
cmake -S tests/consumer -B build/consumer -G Ninja -DAxIom_DIR:PATH=build/install/lib/cmake/AxIom
cmake --build build/consumer
ctest --test-dir build/consumer --no-tests=error --output-on-failure
```

预期共享和静态外部工程都能启动；移动所有权只释放一次、错误串不悬挂、超时不报错。Qt 示例在工具被屏障挂起时主事件循环定时器仍能前进并释放屏障；验证信号线程、子流拉取、取消和最后 `closed()`，不得出现销毁运行中 QThread 的警告。

### WP-11 · 跨语言对拍与发布工程

1. 在 `scripts/parity.mjs` 统一执行 `cargo run -p axiom-agent-runtime --example contract_runner -- tests/contracts build/sdk/parity/rust`、`npm --prefix bindings/axiom-napi run parity`、`ctest --test-dir build/sdk -R '^cpp_parity$' --no-tests=error --output-on-failure`。三个驱动分别在 runtime 的 `examples/contract_runner.rs`、Node 测试目录、05 的 `tests/cpp/`，只消费公共接口，使用同一组桥接动作，分别写 `build/sdk/parity/{rust,node,cpp}/<场景>.json`。脚本用 JSON Schema 先验原始事件，再按 01 归一化，与手写预期及其他两种实现逐会话逐项比较。漏场景、缺字段、游标跳号、重复终态、历史内容不同皆失败，报告场景、语言、seq 与首个差异字段。不可按事件类型排序或屏蔽错误码。
2. `.github/workflows/ci.yml` 矩阵按下表在有对应架构的 runner 运行。先安装工具和获取锁定依赖，再执行 A–E 中与目标相关的测试，不把名称探测或真实模型调用放入测试。每一行都运行 Rust 契约、C 动静态、C++ parity、Qt、Node 和两个桌面 smoke；没有对应本地机器时保存 CI 结果链接，禁止把交叉编译当成运行验证。原生安装包解压到另一目录再跑 consumer，npm 以本地打包的主包与同平台子包在空目录安装并加载，禁止回退到源码树。

|构建目标|GitHub Releases SDK|npm 平台后缀|
|---|---|---|
|`x86_64-pc-windows-msvc`|`win-x64-msvc.zip`，DLL、导入库、独立静态库|`win32-x64-msvc`|
|`aarch64-apple-darwin`、`x86_64-apple-darwin`|两端分别通过后用 `lipo -create` 合并 dylib 与 `.a`，`lipo -archs` 验证双架构，`macos-universal.tar.gz`|`darwin-arm64`、`darwin-x64` 各自 `.node`|
|`x86_64-unknown-linux-gnu`|`linux-x64-gnu.tar.gz`，在 Ubuntu 22.04 glibc 环境构建，保留 SONAME 链接和 `.a`|`linux-x64-gnu`|

3. `scripts/release.mjs` 提供 `--stage`（当前平台）及 `--verify`（合并所有 staging 产物）。版本唯一来源根 `[workspace.package].version`：Cargo、主包/平台包、optionalDependencies、CMake config version、`axiom_version()` 和 tag `v<semver>` 一致；`abi_version=1`、`schema_version=1` 独立，兼容新增字段不改 ABI，破坏性 ABI/JSON 分别升对应版本。对照 04 头文件与导出清单，用 Windows `dumpbin /exports`、macOS `nm -gU`、Linux `nm -D --defined-only` 核对 `axiom_` 函数，`otool -D`、`readelf -d` 核对动态库标识。`dist/` 收集 `AxIom-<semver>-<表中SDK文件名>`、五个 npm tarball、五个 Rust `.crate`、Schema、ABI 说明、宿主接入示例与 SHA256SUMS。各 SDK 包含 C/C++ 头、Qt 适配源码、CMake 配置与许可证。交付 `docs/embedding.md`，用实际可运行示例说明三个宿主的安装、事件泵、工具回填和销毁流程。
4. `.github/workflows/release.yml` 分离无权限 staging 和受保护的发布 job。用 `cargo package --workspace --exclude axiom-napi --locked` 对可发布 workspace 包整体打包验证，新依赖尚未上架时不逐包误判；示例工程置于 workspace 外，`publish=false`。npm 用 `npm pack` 形成平台包和主包。只有显式授权发布且 tag 与制品一致、名称/所有权通过、矩阵全绿、环境凭据齐备，才按 core → providers → runtime → capi → tauri 依次发布 crates 并等待依赖在索引可见，再四个 npm 平台包 → 主包 → GitHub Release。重跑遇已发布版本先核对摘要，相同才跳过，不同则中止。默认只演练打包、安装和校验，不执行抢注、推送、打 tag 或向外部仓库发布。

   [Cargo 打包约束](https://doc.rust-lang.org/cargo/commands/cargo-package.html)：在干净的 CI 检出运行打包验证，`--allow-dirty` 只供本地 staging，不可用于正式发布。独立示例声明自己的 workspace；所有发布包必须能脱离仓库构建，根 `tests/contracts/` 仅在仓库测试时按路径读取，不用 `include_str!` 将仓库外部路径变成打包编译依赖。汇总 job 只取 Linux 的平台无关 `.crate` 和主 npm tarball，其他 job 提供本机平台子包和 SDK，按平台分目录下载防止覆盖。`--verify` 还须对各 job 上传的原始 parity 结果重新执行只读比对，不能重新生成后再比较。

**验收**：各目标完成前序构建和测试，预装 cbindgen、平台原生检查工具；在根依次执行 `node scripts/parity.mjs`、`node scripts/release.mjs --stage`，矩阵汇总下载各 `dist/` 后在 macOS 执行 `node scripts/release.mjs --verify`。预期 5 个场景 × 3 路结果一致，四个 CPU/OS 组合都有运行证据，三个 SDK 压缩包、五个 npm 包和五个 Rust 包齐全，SDK 重定位可用、摘要及版本一致。用 staging 副本分别移走一个平台包、改主包版本、改一条事件 seq，校验器/对拍器必须非零退出并指出差异。

## 端到端完成标准

在 `tests/contracts/tool.json` 固定可重现的最小闭环：`providers=[]`，注册桥 `script` 和 `echo` 工具（要求字符串 `text`），profile 指向 `script`、model 为 `fixture`、tools 只含 `echo`，输入 `{"text":"回显 AxIom"}`。首次请求分两片发送调用 `call_1`、参数 `{"text":"AxIom"}`，usage 为 3/2，finish 为 `tool_calls`，再 `complete(null)`。宿主按事件 ID 回填 `{"is_error":false,"result":"AxIom"}`。第二次请求必须含配对结果；返回 `text_delta` 为 `AxIom`、usage 5/1、finish 为 `stop`，再完成请求。

```text
 1 session.created             7 tool.completed
 2 turn.started                8 iteration.started
 3 iteration.started           9 provider.request
 4 provider.request           10 text.delta
 5 message.completed          11 message.completed
 6 tool.invocation_requested  12 turn.completed
```

最后一条 `reason=complete`、`final_message.content[0].text="AxIom"`、`usage={input_tokens:8,output_tokens:3}`；导出角色恰为 `user,assistant,tool,assistant`。同一脚本改为第 6 条后取消，必须得到一次取消型 `tool.completed` 和唯一 `turn.cancelled`，无第二次模型请求，迟到回填不改历史。再跑 `subagent.json`，验证父子独立序列、子工具回填和父最终结果。以各包验收记录、上述公共向量和安装后消费结果作为交付凭证；实现通过、平台未验证、外部发布未授权三种状态分别报告。
