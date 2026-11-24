# task-2 交付：工具与 MCP 编排（src/tools/）

## 结论（决策先行）

**决策 1：工具统一为一个进程内 `ToolRegistry`**——内置工具与 MCP 工具共用一个命名空间，
MCP 工具注册名为 `mcp:<server>:<tool>`（冒号分隔，LLM function name 合法且无歧义）。
LLM 看到的工具清单 = `registry.llm_functions()`，与 planner 的 tool-call 协议天然对齐。

**决策 2：MCP 客户端按 MCP 2025-06-18 规范自写（~450 行），不引 SDK**。
stdio（tokio::process，行分隔 JSON-RPC，kill_on_drop + CREATE_NO_WINDOW）与
Streamable HTTP（POST + `Mcp-Session-Id`/`MCP-Protocol-Version` 头，SSE data: 兼容提取）双传输。
工具发现 = `initialize` → `tools/list`（cursor 分页，上限 16 页防死循环）。

**决策 3：dispatch 六段流水线，全部失败路径返回结构化错误码**
`存在性 → guard(白名单/熔断/循环) → schema 校验 → 副作用确认钩子 → 并发闸门+超时 → 熔断反馈+审计`。
错误码：`E_PARAM / E_GUARD / E_TIMEOUT / E_MCP / E_BUDGET / E_CANCELLED / E_RATE / E_INTERNAL`。

**决策 4：并发模型**——`SideEffect::{Read, Write, Irreversible}`：Read 并发 ≤4
（`Arc<Semaphore>` owned permit），Write/Irreversible 先锁 `write_gate` Mutex 再取 permit
（等效全局串行，防止多写竞态与 QQ 限频放大）。超时按 `ToolDef.timeout_secs`，
缺省回落 `agent.tool_timeout_secs`（config.rs:103 = 30s measured）。
Planner 层同层并发：DAG 中依赖全部就绪的节点一批 ≤`MAX_PARALLEL_NODES=4` 个
并发执行（`join_all`，planner/mod.rs run 的 'levels 循环）；`tokens_used` 预算计数
为 AtomicU64 共享累加；Write 工具并发申请时由 write_gate 自动退化为串行，语义不变。

## 机制（为什么能成）

- **schema 即契约**：`ToolDef.input_schema` 是 JSON Schema 子集，同时用于
  (a) LLM function 定义（`to_llm_function()`）、(b) dispatch 前参数校验、(c) MCP inputSchema 原样透传。
  一份 schema 三处消费，杜绝 LLM 参数漂移进执行层。
- **守卫前置**：guard.check_tool_call 在任何执行前拒绝（白名单/熔断 Open）；循环判定在 planner::LoopDetector（连续同 tool+args 且观测无进展，节点结束重置），非 guard 全局计数，
  熔断阈值复用 guard 常量（5 失败/10min → Open 300s，measured from src/guard/mod.rs）。
- **写钩子（已接线）**：非 Read 工具执行前过 `confirm_hook: Option<ConfirmHook>`；
  IM 场景完整链路已落地——dispatch 确认钩子在 `src/confirm.rs::PendingConfirms` 注册
  待确认项（conv+user 维度，TTL=群被动窗口 60 分钟），QQ 推送
  「⚠️ 工具 X 需要你确认：回复 confirm <确认码> / cancel」；用户下一条消息
  在 runtime 事件循环里短路处理（LLM 之前）：`confirm <码>`/`confirm`（唯一待确认项）
  → 取出待执行项走 dispatch（放行路径与 execute 共用同一角色 allowlist，shell 仍需 admin）
  → 回复 ✅/❌ 结果；`cancel`/`取消` → 丢弃。同 conv+user 只保留最新一条。
- **shell 输出契约**：`{exit, success, truncated, stdout, stderr}` 结构化返回，
  stdout/stderr 各自截断（3000/1500），exit code 永远保留；
  `cwd` 参数可选，必须命中 `guard.shell_allow_dirs` 白名单，默认取第一个允许目录。
- **多 Agent 协同工具（admin-only）**：`spawn_task`（创建任务+发 TaskAssign 信封）、
  `send_to_agent`（UserMessage 信封）、`interrupt_agent`（DFS 级联取消）、
  `read_agent_inbox`（Read，主 Agent 收件箱）。三者均在 `guard/policy.rs::ADMIN_ONLY_TOOLS`，
  非 admin 与子 Agent worker 默认工具集自动剔除（防递归派生）。
  Worker 执行循环 `Runtime::subagent_worker_loop`（2s 轮询 worker-1 信箱，
  CAS 占坑 Running+30s lease → 按 DispatchPayload.tool_allowlist 限权跑 Planner →
  Completed/Failed 落任务表 + TaskResult 信封回传）。
- **MCP 隔离**：每 server 一个 `Arc<AsyncMutex<McpClient>>`（同 server 串行），
  池在 runtime 启动时 `McpPool::from_config` 建立并 `set_pool()` 注入静态槽；
  桥接体 `McpBackedTool` 只持名字，运行期查池，server 死了报 `E_MCP` 而非崩进程。

## 可执行主体（文件与关键签名，全部已落地并通过 cargo check）

| 文件 | 关键项 |
|---|---|
| `src/tools/schema.rs` | `validate(instance:&Value, schema:&Value)->Result<(),String>`——type/required/properties/enum/minimum/maximum/items 子集校验 + 单测 |
| `src/tools/registry.rs` | `SideEffect`、`ToolDef{..}+to_llm_function()`、`trait Tool{run(args)->Pin<Box<dyn Future<Output=AppResult<Value>>>>}`、`Registry::new/register/register_mcp_tools/list/llm_functions/dispatch/allowlist`、`args_hash()`(DefaultHasher 16hex)；常量 `MAX_READ_CONCURRENCY=4` |
| `src/tools/mcp.rs` | `McpClient::{connect_stdio/connect_http/initialize/list_tools/call_tool/shutdown(&mut self)/server_version}`；`McpToolDef{name,description,input_schema}`；常量 `PROTOCOL_VERSION="2025-06-18"`, `IO_TIMEOUT_MS=30_000`, `STDIO_KILL_GRACE_MS=3000`, `MAX_TOOLS_PAGES=16` |
| `src/tools/mcp_pool.rs` | `McpPool::{from_config/get/servers/shutdown}`、`call_mcp_tool(server, tool_name, args)`（桥接纯函数）、`set_pool()`；错误路径：池未装配/服务器未连 → `AppError::Mcp` |
| `src/confirm.rs` | `PendingConfirms::{register/approve/approve_latest/cancel/peek}`、`Pending{tool,args,trace_id,msg_id,token,created_ms}`、常量 `CONFIRM_TTL_MS=5*60_000`；4 单测 |
| `src/lib.rs` | 已加 `pub mod tools;`（measured，m00152） |

内置工具注册入口（runtime 装配段，其他成员按此签名实现 Box<dyn Tool>）：
`registry.register(ToolDef{..}, Box::new(MemTool{..}))`，至少五件套：
`memory.search/memory.write`（接 MemoryStore.recall/add）、`task.manage`（tasks 表）、
`subagent.spawn/kill`（接 task-7 状态机）、`shell.run`（GuardCfg.shell_allow_dirs 白名单）、
`http.fetch`（过 guard.check_http_url）。MCP 侧由 `register_mcp_tools` 批量挂入。

## 占位符表

| 占位符 | 取值方式 |
|---|---|
| `[MCP_SERVER_CMD]` | config.toml `[mcp]` 数组项 `command`（stdio），如 `npx` |
| `[MCP_SERVER_ARGS]` | 同上 `args`，如 `["-y","@modelcontextprotocol/server-filesystem","D:/data"]` |
| `[MCP_HTTP_URL]` | 同上 `url`（transport="http"），如 `http://127.0.0.1:8808/mcp` |
| `[TOOL_NAME]` | MCP 工具注册名 = `mcp:<server>:<tool>`；内置 = 各注册名 |
| `[ALLOWLIST]` | 主 Agent = 全部注册名；子 Agent 由任务 payload 下发（task-7 契约） |
| `[CONFIRM_HOOK]` | agent 层注入的确认回调；IM 场景回推会话等待用户 yes/no |
| `[TOOL_TIMEOUT]` | `ToolDef.timeout_secs` 或回落 `agent.tool_timeout_secs`（默认 30s） |

## 授权与确认（MCP 减负）

一台 MCP 服务器常带几十个工具，逐个点「永久允许」会撞上 QQ 被动回复 5 条/消息的配额。
现在的判定链按顺序短路（`src/tools/registry.rs` `plan_side_effect`）：

| 顺序 | 条件 | 结果 |
|---|---|---|
| 1 | `deny_tools` 命中（精确或 `prefix*`） | 不注册该工具 |
| 2 | `trust = "read-only"` 且工具带写语义 | 不注册 |
| 3 | `trust = "full"` | `Read`（零确认） |
| 4 | `annotations.readOnlyHint = true` | `Read` |
| 5 | `annotations.destructiveHint = true` | `Irreversible`（**每次**确认，任何授权都不跳过） |
| 6 | `allow_tools` 命中 | `Read`（配置即预授权） |
| 7 | 其余 | `Write`（首次确认后可 `grant`） |

注解由第三方服务器自报，只用于放宽分级——恶意服务器谎报 `readOnlyHint` 等价于它自己被信任，
所以默认 `trust = "ask"`，不要给不明来源的服务器 `full`。

回复里的授权命令（无需管理员权限，按 `conv|user` 隔离）：

```
grant mcp_gh                  整台服务器永久放行（规范化为前缀 mcp_gh_）
grant mcp_gh_delete_issue     单个工具永久放行
grant all                     全部需确认工具一次永久放行（Irreversible 仍逐次确认）
grant session mcp_gh_         会话级，1 小时自动失效（`grant session all` 同理）
grants / 授权列表              看当前授权清单（标出永久 vs 会话级）
revoke mcp_gh / revoke all    撤销（含前缀批量撤销）
```

永久授权落在 SQLite `grants` 表（`expires_at = 0`），重启后依然有效，
按 `conv_id + user_id` 隔离——别人不会继承你的授权。

确认卡片对 MCP 工具会多出一个「➕ 允许整台服务器」按钮，回调数据 `grant mcp_<server>_`。

### 存储与迁移

- `grants` 表新增 `expires_at INTEGER NOT NULL DEFAULT 0`（0 = 永久，>0 = 到期毫秒）；
  老库由 `Db::alter_add_column` 幂等补列（`duplicate column` 视为已存在）。
- 前缀授权 = 行内 `tool` 以 `_` 结尾，`is_granted` 用 `instr(?3, tool) = 1` 前缀匹配。
- 轮次快照（`turn_grants`）优先于实时授权：入站消息入队时钉住当时的永久授权，
  之后 `revoke` 不追溯正在跑的这一轮。

### 验证

```bash
cargo test --lib tools::registry::mcp_policy_tests   # 5 passed：分级/deny 优先/前缀预授权
cargo test --lib confirm                             # 10 passed：前缀/过期/永久/快照
minibot config check -c config.example.toml          # trust 三值合法；非法值报 [错误] mcp[0].trust
```

## 执行与验证

```bash
cargo check                 # 0 error（measured 2026-11-20）
cargo test --lib -- tools:: # 3 passed（rpc_req_shape / resp_and_sse_parse / object_required_and_types）
```
端到端最小验证（stdio MCP）：
```bash
# config.toml 增：[[mcp]] name="fs" transport="stdio" command="npx" args=["-y","@modelcontextprotocol/server-filesystem","D:/tmp"]
cargo run   # 启动日志应出现 mcp:<server> 工具注册数；随后 LLM tool-call 名 "mcp:fs:list_directory" 走通
```
成功判据：`dispatch` 返回 `{"ok":true,"tool":"mcp:fs:list_directory","latency_ms":..,"data":{"text":..}}`，
audit 表新增一行 kind=tool_call。

## 失败分支

1. **MCP server 启动失败/握手超时**（30s）→ `from_config` 直接 `AppError::Config/Mcp`，fail-fast；
   改法：先 `MCP_SERVER_CMD` --version 手测；HTTP 型确认 url 与 `Mcp-Session-Id` 支持。
2. **工具超时** → `E_TIMEOUT`，guard.tool_result(false) 计入熔断；连续 5 失败 10min 内 → Open 300s
   全部工具被拒（`E_GUARD`）；复测：把 `timeout_secs` 调 1 秒打慢工具观察熔断日志。
3. **LLM 乱传参数** → `E_PARAM`（schema 校验拦截，不进执行体）；回归：单测
   `object_required_and_types` 已覆盖 required/type/enum。

## 回滚清理

- 本模块新增文件均可整体删除：`src/tools/`（4 文件）+ `src/lib.rs` 中 `pub mod tools;` 一行；
  无 DB schema 变更（audit/tool_calls 表由 store 层负责）。
- 进程清理：`McpPool::shutdown()` 在 runtime 退出前调用——先关 stdin，宽限 3s，
  `kill_on_drop(true)` 兜底杀子进程（Windows 下 CREATE_NO_WINDOW 不弹黑框）。
- git 还原：`git checkout -- src/lib.rs && rm -rf src/tools`（若已入库则 revert 对应 commit）。
