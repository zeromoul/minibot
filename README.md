# minibot

QQ 官方机器人（API v2）+ 多 Agent 协同 + 记忆/自进化 + 工具与 MCP 的 Rust 单机实现。

## 模块地图

| 模块 | 路径 | 职责 |
| --- | --- | --- |
| QQ 事实层 | `src/qq/{token,api,gateway,types}.rs` | getAppAccessToken、WS 主循环（Hello→Identify/Resume→READY→心跳、op7 重连、op9 校验失败）、群/单聊消息收发（群被动窗口 60min/单聊 5min + msg_seq 去重） |
| 运行时装配 | `src/runtime.rs` | 事件去重 → 防护三道闸 → 短期记忆/压缩 → 记忆检索 → 直答 / Planner → 内置五件套 + MCP → 分段回复；`maintenance_loop` 孤儿回收 + 遗忘扫描 |
| 规划推理 | `src/planner/mod.rs` | Plan-and-Execute + ReAct + Reflexion-lite；节点 ≤12、重规划 ≤2、终止四条件 |
| 上下文记忆 | `src/context/*` | 7 段 token 预算、FTS5+向量双路 RRF 检索、遗忘评分（audit 可回滚）、Embedder（HTTP + 哈希兜底） |
| 多智能体 | `src/agent/mod.rs` | 星型 Supervisor/Worker、信封先落库、任务九态 CAS、lease 30s、中断级联 DFS |
| 工具/MCP | `src/tools/*` | 统一 dispatch 六段流水线、Read≤4 并发 Write 串行、MCP stdio/HTTP 客户端（规范 2025-06-18）、命名空间 `mcp:<server>:<tool>` |
| 防护评测 | `src/guard/mod.rs`、`docs/eval-defense.md` | 限频、注入分类、URL SSRF 拦截、输出脱敏、熔断（5 失败/10min→Open 300s）、审计 |

## 快速开始

1. `cargo run` —— 首次运行若 `config.qq.app_id/app_secret` 为空，自动进入**扫码绑定**：终端打印二维码，用手机 QQ 扫一下即可，AppID/AppSecret 自动解密写入 `config.toml` 并继续启动（与 openclaw-qqbot 相同的 q.qq.com/lite 协议；二维码过期自动刷新）。
2. 编辑 `config.toml` 填 `llm.api_key`（QQ 凭据已自动写入）。
3. 默认沙箱 `sandbox=true`；先在测试群/测试单聊验证。
4. 验证：`cargo test --lib`（37 个单测）；对 bot 发「你好」→ 回复；发「记住：我喜欢咖啡」→ 再问「我喜欢什么」→ 用记忆回答。

## Skill（技能）

Skills 目录默认 `skills/`（`MINIBOT_SKILLS_DIR` 可覆盖）。`always: true` 的技能全文常驻 system prompt；其余只列摘要，模型按需 `read_file` 读取全文（nanobot 同款渐进式加载）。

## 定时任务与 Heartbeat

- **cron**：对 bot 说「每天早上 9 点提醒我…」→ 模型调 `cron_create`（支持 `at` 一次性 / `every` 间隔 / `cron` 表达式三种调度），到点自动执行并把结果回投原会话。管理：`cron_list` / `cron_pause` / `cron_resume` / `cron_delete` / `cron_run`（跨会话操作需 admin，`heartbeat` 任务受保护）。停机错过的任务不补跑。
- **heartbeat**：编辑工作目录下 `HEARTBEAT.md` 的 `## Active Tasks` 段写下巡检任务（间隔 `[agent] heartbeat_minutes`，默认 30 分钟）。bot 定期读取并执行，结果先经「值得通知」评估（fail-closed），只有值得打扰你的才推送到最近活跃会话——监控类用 heartbeat（只报异常），提醒类用 cron（到点必发）。

## 日志排错

技能 = Markdown 指令包，nanobot 同款渐进式加载（无关键词触发，由 LLM 自主决定何时读取）：

1. 在 `skills/` 下放一个 `.md`（环境变量 `MINIBOT_SKILLS_DIR` 可改目录），格式见 [skills/daily-report.md](skills/daily-report.md)：`---` frontmatter 声明 `name` / `description` / `always`（true = 全文常驻 system prompt），正文为给 LLM 的步骤指令。
2. 注入规则：`always: true` 的技能全文进 system prompt `# Active Skills` 段；其余技能在 `# Skills` 段只列摘要（name — description — 文件路径），模型按需 `read_file` 读全文后遵循执行。直答（system prompt）与规划任务（goal 前缀）两条路径均生效。
3. 启动时自动加载，单个文件解析失败只 warn 跳过；目录缺失 = 空技能集。
3. 命中后直答把正文包在 `<skill>` 段注入，规划任务把正文附加到任务目标前。

## 日志排错

- 双写：console + `logs/minibot.log.YYYY-MM-DD`（按天滚动，无 ANSI，带时间/目标/行号）。
- 级别：`RUST_LOG` 环境变量，默认 `info,minibot=debug`；只要 HTTP 全文用 `RUST_LOG=debug`。
- 覆盖点：收到消息/路由决策/每分段发送/回复完成（runtime）；QQ `/gateway` 与消息收发请求+响应（qq::api）；LLM 请求/回复/HTTP 失败全文（llm::client）；工具调用耗时与错误（tools::registry）；WS 生命周期（qq::gateway）。
- 持久化排查数据：`route_log`/`cost_ledger`/`tool_calls`/`audit` 表（`sqlite3 minibot.db "select * from audit order by ts desc limit 20"`）。

## 设计文档

- `dist/DESIGN-NOTES.md` — 8 位专家设计定案 + QQ API v2 官方事实核对。
- `docs/eval-defense.md` — 防护与评测矩阵。
- `docs/tools-mcp.md` — 工具注册与 MCP 接入手册。
