# /mcp 迁移 rmcp 设计

目标：`/mcp` 端点从手写 JSON-RPC/HTTP 层迁移到 rmcp 3.x（官方 rust-sdk）的 Streamable
HTTP 服务端。工具逻辑不变，只换协议/传输壳。版本声明 `"3.11"`（semver 浮动，实际解析
3.13.0——调研期核对过 3.11 与 3.13 关键内部一致，3.13 对坏 JSON 的回包比 3.11 更好：
400 + JSON-RPC -32700/-32600 而非 3.11 的无码 415）；features：`server` +
`transport-streamable-http-server`（默认 features 另含 base64/macros，无害）。

## 1. 关键调研结论（决定方案形态）

读 rmcp-3.11.0 源码（cargo registry 缓存）得出的四个事实：

1. **HTTP 服务端是 tower 服务，不是 axum 路由**。`transport-streamable-http-server`
   的 `StreamableHttpService` 实现 `tower_service::Service<http::Request<B>>`
   （B 泛型，`Error = Infallible`，`Response = Response<BoxBody<Bytes, Infallible>>`），
   axum 在 rmcp 里只是 dev-dependency。tower-service 0.3 与 axum 0.7（tower 0.4）同一
   Service trait——**`Router::route_service("/mcp", …)` 直接可嵌，workspace 无需升 axum 0.8**。
2. **会话由 `SessionManager` trait 管理**，默认 `LocalSessionManager`：initialize 时生成
   uuid v4 会话 id（`session_id()`），响应自动回签 `Mcp-Session-Id` 头；会话内每条请求走
   `create_stream` 的 per-request SSE 通道；DELETE 关会话；**默认 5 分钟空闲回收**
   （`SessionConfig::keep_alive`，防代理静默断连留下的僵尸会话）。
3. **legacy 会话模式下，请求的响应一律是 `text/event-stream`**（`json_response` 配置只在
   无会话模式生效）：POST 回 200 + SSE 头立即返回，工具在会话 worker 里执行，结果作为
   SSE `data:` 事件送达后流关闭；通知（无 id）回 202 空体。SSE 帧带 3s retry priming、
   15s keep-alive 注释——**长调用（5 分钟脚本）无请求超时**，靠 keep-alive 保活。
4. **类型化模型不认自定义字段**：`InitializeResult` 是 non_exhaustive 定型结构
   （protocolVersion/capabilities/serverInfo/instructions/_meta），无法携带
   `session_token` 这类顶层自定义字段；但 `RequestContext.extensions` 会携带 rmcp 注入的
   `http::request::Parts`，handler 能从里面读回 `Mcp-Session-Id` 头——会话身份从
   "服务端自签 + 回签" 变为 "rmcp 签发 + handler 读取"，不丢语义。

## 2. 架构映射

三层结构不动，只换最外层：

```
迁移前
  axum POST /mcp (access_http::mcp)     ← access 保护 + select! 竞态 + 会话头回签 + 202 映射
    └ mcp::handle_request(_with)        ← 手写 JSON-RPC 分发（工具/别名/扩展/prompt/error）
        └ mcp_ext::McpExtension         ← devicerack 等 600+ 行扩展（JSON 面）

迁移后
  axum route_service("/mcp")            ← rmcp StreamableHttpService（tower）
    │   协议壳：会话/202/404/415/SSE/Host 校验
    │ + access_http::mcp_guard 中间件   ← blocked_all 403 + 策略竞态早段 403
    └ mcp_http::McpService (ServerHandler)  ← rmcp 类型 ↔ JSON 边界转换（薄壳）
        └ mcp::handle_request 的 JSON 面（原样保留，含 MCP_SESSIONS 注册表）
            └ mcp_ext::McpExtension    ← 新增 session_ended 回调
```

文件去向：

| 文件 | 动作 |
|---|---|
| `Cargo.toml`（workspace + crates/server） | 加 `rmcp = "3.11"`（features 如上） |
| `src/mcp.rs` | 逻辑不动；把 tools/list、tools/call、prompts 的结果体拆成 `pub(crate)` 构造器，供 JSON 面与 rmcp 壳共用（单一真相，两路输出逐字节一致） |
| `src/mcp_http.rs`（新） | `McpService`（`ServerHandler` 实现）+ `streamable_http(state)` 工厂（`StreamableHttpService::new` + `LocalSessionManager` + 配置） |
| `src/access_http.rs` | 删 `mcp()` handler；新增 `mcp_guard` 中间件（blocked_all → 403；订阅策略 revision，`select!` 竞态 → 403） |
| `src/lib.rs` | `base_router`：`.route("/mcp", post(…))` → `.route_service("/mcp", mcp_http::streamable_http(state)).route_layer(from_fn(access_http::mcp_guard))`；AppState 字段与公共 API 零变化 |
| `tests/mcp_http.rs` | 改造：SSE 帧解析 helper + 全量验收点（见 §7） |
| `crates/devicerack/*` | **零改动**（mcp_topo 与其测试继续直调 `handle_request`） |
| `docs/topo-hub-design.md` | 第 88 行"结果体同时带 session_token 字段兜底"一句随 Q1 结论修订 |

McpService 各方法的落点（全部复用 JSON 面，不复制逻辑）：

- `get_info()`：serverInfo.name 走 `extensions.server_name()` 兜底 "serial-studio"；
  version 同 `env!("CARGO_PKG_VERSION")`；capabilities 显式构造
  `{"tools":{"listChanged":false},"prompts":{"listChanged":false}}`（与现 JSON 逐字节一致）。
- `supported_protocol_versions()`：只报 `[V_2024_11_05]` → 协商恒定回 2024-11-05（现状）。
- `list_tools`/`get_tool`/`call_tool`/`list_prompts`/`get_prompt`：调 mcp.rs 构造器拿结果体
  JSON，serde 转成 rmcp 类型。rmcp 对 legacy 协议端自动剥 `resultType` 等 2026-07-28 新字段，
  wire 形状不膨胀。
- `on_custom_request`：覆写为 `-32601 "Method not found: {method}"`（rmcp 默认消息缺
  "Method not found: " 前缀，覆写保持文案）。
- `call_tool` 内：principal 解析（工具参数 token > `Mcp-Session-Id` 头 > 匿名）与
  mcp.rs 现逻辑同构；外围加 `select!` 对策略 revision 的竞态（见 Q4）。

## 3. 六个设计问题的回答

### Q1 会话标识映射

**结论：rmcp 的 `Mcp-Session-Id`（uuid v4，rmcp 签发回签）就是 token；结果体
`session_token` 字段移除。**

- 三通道 → 两通道：`initialize` 结果体自定义字段在 rmcp 类型化 `InitializeResult`
  （non_exhaustive，序列化走定型 struct）里无法携带——除非在 HTTP 层做响应体重写
  （现在响应是 SSE 帧，为注入一个字段解析再重组整条流，脆弱且得不偿失）。头通道是
  MCP 规范的标准通道，Codex 等标准客户端本就只认头；工具参数 `token` 通道原样保留
  （手工脚本仍可用）。`port_open` 等工具描述里"initialize 取 token（标准客户端自动带头）"
  的文案在两通道下依然准确，逐字节不动。
- principal 解析不变：工具参数 token > Mcp-Session-Id 头 > 匿名（头现在从
  `RequestContext.extensions` 里的 `http::request::Parts` 读，等价于现 handler 的入站头）。
- `MCP_SESSIONS`（token → SessionId）注册表不动：`session_for` 惰性建（port_open 首次
  调用时），`mcp_session_of` 供 devicerack 租约强释放查回——devicerack 的租约按 token
  收回，token 就是客户端每次请求带的头值，链路成立。
- 行为差异：无头的第三方脚本原来可从结果体抄 `session_token`，迁移后只能走头或参数。
  现网已知客户端（Codex）走头，不受影响。

### Q2 McpExtension 去留

**结论：原样保留 JSON 面，不迁 rmcp 原生动态工具模型。**

rmcp 原生路径（`#[tool_router]` 宏 + schemars 派生 schema）要求把 10 内置工具和
devicerack 600+ 行的中文描述/手写 inputSchema 重写为类型定义——正是"工具名/描述/schema
逐字节不变"约束最忌惮的重写面，且 devicerack 是独立平级产品（动它等于跨仓同步发版）。
保留 JSON 面后，扩展分发机制保持不变，新增会话结束回调；rmcp 壳只在边界做 `Value ↔ rmcp::model::Tool/CallToolResult`
的 serde 转换（同一 BTreeMap 序，逐字节稳定）。后续项：若 rmcp 长期演进出新能力
（tasks/skills 等）而 JSON 面追不动，再评估把扩展迁移为原生 ToolRouter——单独立项，不进本次。

### Q3 axum 版本半径

**结论：零升级。** rmcp 3.11 的 HTTP 服务端是 tower 服务（axum 仅其 dev-dependency，
见 §1.1），`route_service` 直接嵌进 axum 0.7 路由；`http` 两侧同为 1.x 同一实例，
`http::request::Parts` 类型贯通。`:param`→`{param}`、ws 模块回归等 0.8 连锁一律不存在。

### Q4 access 竞态保护落点

**结论：两段复刻，粒度不变。**

1. `mcp_guard` 中间件（包住 rmcp 服务）：进门先查 `blocked_all` → 403；再订阅策略
   revision，`select! { biased; 策略变更 → 403, next.run(req) → 放行 }`——覆盖"请求
   刚到、响应头未发出"窗口，语义同现 handler。
2. 中间件将入口 revision 放入 HTTP 请求扩展。`McpService::call_tool` 先核对入口版本与
   当前策略，再以同一入口版本挂 `select!`：rmcp 会话模式下 200/SSE 头在工具执行前
   就返回，中间件管不到执行段——在 call_tool（唯一写类入口，其余方法只读）内部竞速，
   策略变更即中止在途调用，回 JSON-RPC 错误事件。

偏差：在途请求被切断时的呈现从"HTTP 403"变为"SSE 流里的 JSON-RPC 错误（HTTP 200）"——
rmcp 的响应模型是先发 200 头再流结果，这是壳层不可逾越的形态差；"新请求一律 403、
在途请求一律被切断"的保护力度不变。读类方法（tools/list 等）不再被竞速切断
（现实现整请求竞速；只读操作被 403 无保护价值）。

### Q5 GET/SSE 与 DELETE

**结论：保留 rmcp 默认行为，两者都开。**

- GET（独立 SSE 流）：本产品无服务端推送出口，流常态为空 + 15s keep-alive 注释。
  保留它换来 rmcp 的标准会话语义（SEP-2260 服务端请求路由靠这套通道）；成本是一条
  挂着的 HTTP 连接。中间件只覆盖响应头返回前的阶段。
- DELETE 和空闲超时都会结束 rmcp 会话。最后一个服务引用释放后，异步移除会话头对应的
  `MCP_SESSIONS` 记录，调用 `release_all` 释放端口，再通知 devicerack 清理影子缓冲和租约。
  工具参数指定的独立 token 不随 HTTP 会话结束。
- 空闲回收：`SessionConfig::keep_alive` 默认 5 分钟，保留（防僵尸会话）。空闲超时后
  客户端下一请求得 404，按规范 re-initialize——与今天"任何断线重连都会换新 token"一致，
  非回归。`init_timeout`（60s）同理保留。

### Q6 长调用

**结论：无请求超时，零配置。** 逐层核实：rmcp tower 层无 per-request timeout（配置面
只有 SSE keep-alive/retry、会话空闲 5min、initialize 等待 60s、body 4MiB 上限）；
会话 worker 对在途 handler 无限时；`serve_*` 只在 HTTP 客户端断连时取消在途 handler
（`#857` 机制）——与本仓现状一致（axum/hyper 断连即 drop handler future）。5 分钟脚本
期间 SSE 流每 15s 发 keep-alive 注释，连接不会被中间设备掐断。无需配置任何超时值。

## 4. 迁移前后行为对照

| 方面 | 迁移前 | 迁移后 | 定性 |
|---|---|---|---|
| 工具名/中文描述/inputSchema | JSON 常量 | 同一常量经 serde 往返（BTreeMap 序不变） | 逐字节一致 |
| 5 个旧粒度别名 | 清单隐藏、可调用 | 同（分发逻辑未动） | 一致 |
| prompts 两条 | JSON 常量 | 同一常量 | 逐字节一致 |
| serverInfo.name / protocolVersion | serial-studio(-分叉自报) / 2024-11-05 | 同（get_info + 版本只报 2024-11-05） | 一致 |
| capabilities | `{"tools":{"listChanged":false},"prompts":{"listChanged":false}}` | 显式同构构造 | 一致 |
| 通知（无 id） | 202 空体 | 202 空体（rmcp accept_message） | 一致 |
| 会话头 | 自签 uuid 回签 + 体带 session_token | rmcp 签发回签；体字段移除 | 头一致；体字段移除（Q1） |
| principal 三级 | 参数 > 头 > 匿名 | 同（头经 extensions 读取） | 一致 |
| 请求响应编码 | application/json 单体 | text/event-stream 单事件流（200 头先回） | **形态变化**（标准客户端均支持） |
| 坏 JSON | 200 + `-32700` | 400 + `-32700`（rmcp 3.13 带码回包） | 状态变化，错误码保留 |
| 有 id 无 method | 200 + `-32600` | 400 + `-32600`（id 保留） | 状态变化，错误码保留 |
| 未知方法 | 200 + `-32601 Method not found: X` | 同码同文案（on_custom_request 覆写） | 一致 |
| initialize 缺 params | 200 + 正常 initialize | -32601（反序列化落 CustomRequest） | 变化（边缘） |
| 未知 Mcp-Session-Id | 忽略，照常应答 | 404（客户端按规范 re-initialize） | 变化（更规范） |
| 无头会话消息（含通知） | 照常应答（通知 202） | 400（会话契约：会话消息必须带头） | 变化（标准客户端不会走到） |
| DELETE /mcp | 405 | 202（结束会话） | 变化（更规范） |
| GET /mcp | 405 | 独立 SSE 流（需会话头；无推送出口，常态为空） | 变化 |
| Accept 头 | 不校验 | 须同时接受 application/json 与 text/event-stream | 变化（标准客户端满足） |
| 请求体上限 | 无 | 4 MiB（`max_request_body_bytes` 默认） | 变化（宽裕） |
| Host 校验 | 无 | rmcp 默认只认 loopback → **`disable_allowed_hosts()` 关闭**，保持 LAN 直连可用 | 显式对齐现状 |
| 批量数组体 | 被当通知 → 202 | 415（协议已移除 batch） | 变化（边缘） |
| blocked_all / 策略竞态 | 403 | 新请求 403；在途改回 JSON-RPC 错误事件 | 保护力度一致（Q4） |
| enable_scripting 闸/保护模式拒脚本/`restricted` 端口过滤/脚本 semaphore/日志随响应 | JSON 面内 | 未动 | 一致 |
| devicerack 租约强释放 | `mcp_session_of(token)` | 未动（token=头值，链路成立） | 一致 |
| ss-server 公共 API | create_state/create_router/AppState | 签名零变化 | 一致 |

## 5. 分步实施顺序

1. **依赖**：workspace 与 ss-server 加 rmcp；`cargo check -p ss-server` 过（拉新依赖树）。
2. **mcp.rs 拆构造器**（纯重构，不改行为）：`tools_list_value` / `call_tool_value` /
   `prompts_list_value` / `prompts_get_value` 从 `handle_tools_*` / `handle_prompts_*`
   拆出，`handle_request_with` 改调构造器；跑 `cargo test -p ss-server` 全绿。
3. **rmcp 壳**：新建 `mcp_http.rs`（McpService + 工厂）；`access_http.rs` 的 `mcp` 改为
   `mcp_guard` 中间件；`base_router` 接线。
4. **HTTP 验收测试**：重写 `tests/mcp_http.rs`（SSE 帧解析 helper + §7 全点）。
5. **全量回归**：`cargo test -p ss-server`、`cargo test -p devicerack`、
   `cargo check --workspace`；按验收口径逐条核对。
6. **文档尾巴**：`docs/topo-hub-design.md` 会话段一句修订。

不 commit/push/建分支；全部改动留工作树等确认（本仓固定流程）。版本号不动。

## 6. 风险清单

| 风险 | 概率 | 缓解/退路 |
|---|---|---|
| SSE 响应形态破坏裸 curl/手写脚本消费方（README「Raw JSON-RPC」段落读者） | 高（该段读者） | rmcp legacy 会话模式无 json 响应开关（仅无会话模式有，而本产品必须会话）。接受并在收尾报告置顶标注；README 该段补一句"响应为 SSE 帧" |
| rmcp 3.11 依赖树膨胀（schemars/sse-stream 等）拉长编译 | 低 | 接受；`server` feature 本就含 schemars，无更小 feature 组合 |
| `http` 版本两侧漂移导致 Parts 类型不通 | 低 | 同 semver major，cargo 单实例；编译期即报错，兜底为改用 per-session 实例内 token（备用方案，见下） |
| 会话空闲 5min 后 404 引发频繁 re-initialize（长间隔工具调用） | 中 | rmcp 默认；与现状断线重连语义一致。若实测困扰，调 `SessionConfig::keep_alive` 一行即可 |
| serde 转换丢字段（如 Tool 新字段非对称） | 低 | 验收测试做"JSON 面 vs HTTP 面"全量逐字节比对（§7.4），一票拦截 |
| Windows 上 tokio/mio 死端口 connect 挂死 | 已知坑 | 测试一律 `bind 127.0.0.1:0` 真实监听器，不连不存在的端口 |
| 并行测试 set_var 配置目录互踩 | 已知坑 | 沿用"同二进制共享同一路径"纪律，新增测试遵守 |

**退路（若 rmcp 壳在实现期撞上不可逾越的限制）**：会话身份退回 per-session 实例内自签
token（工厂每会话建一个 McpService，initialize 时 `session_for` 注册、call_tool 用实例
token 兜 principal），wire 形态与现方案一致；仅会话管理多一层自维护。

## 7. 测试计划

基线守护（不动逻辑，迁移前后全绿）：

- `cargo test -p ss-server`：65 lib（mcp.rs 单测全数保留——它们打 JSON 面，是
  工具语义的权威回归）+ 57 集成。
- `cargo test -p devicerack`：mcp_topo 4（直调 handle_request，零改动应零变化）。

HTTP 层验收（`tests/mcp_http.rs` 重写，真实监听器 `127.0.0.1:0`，裸 HTTP 客户端，
SSE 帧解析 helper）：

1. 通知（无 id）→ 202 空体（原断言保留）。
2. 握手三步：initialize（带 params）→ 200 + `Mcp-Session-Id` 头 + SSE 内 JSON-RPC 响应
   （serverInfo.name=serial-studio、protocolVersion=2024-11-05、无 session_token 字段）
   → 带头通知 → 202 空体 → 带头 tools/list → 200。
3. tools/list 描述逐字节：HTTP 面输出与 JSON 面 `handle_request` 输出全量比对
   （`serde_json::to_string` 相等）——Q2/硬约束的一票测试。
4. serial_list 可调；serial_status 别名隐藏可调（isError 为空）。
5. prompts/list 两条；prompts/get serial_script_guide 文本含 "expect"。
6. ping → `{}`。
7. 未知方法 → SSE 错误事件 -32601；坏 JSON → 400 + -32700；无头通知 → 400。
8. access blocked_all → 403（`AccessControl::configure` 置 enabled+scope=All）。
9. 端口过滤 `restricted`：保护模式下的 serial_list 不含受限口（已有 lib 测试覆盖 JSON
   面，HTTP 面抽一条冒烟即可）。
