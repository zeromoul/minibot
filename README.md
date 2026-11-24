# minibot

QQ 官方机器人（API v2）+ 多 Agent 协同 + 记忆/自进化 + 工具与 MCP 的 Rust 单机实现。

## 模块地图

| 模块 | 路径 | 职责 |
| --- | --- | --- |
| QQ 事实层 | `src/qq/{token,api,gateway,types}.rs` | getAppAccessToken、WS 主循环（Hello→Identify/Resume→READY→心跳、op7 重连、op9 校验失败）、群/单聊消息收发（群被动窗口 60min/单聊 5min + msg_seq 去重） |
| 扫码绑定 | `src/qq/bind.rs` | q.qq.com/lite 建任务→终端二维码→2s 轮询→AES-256-GCM 解密凭据→写 `config.toml` |
| 进程生命周期 | `src/service.rs` | 前台/后台/系统服务三形态：state JSON + 文件锁 + 平台脱离标志 + stop 标志优雅退出 |
| 配置体系 | `src/config.rs`、`src/hotcfg.rs`、`src/onboard.rs` | 全量默认值 + `${ENV}` 内存展开 + `MINIBOT_*` 覆盖 + 逐字段校验；`hotcfg` 2s 轮询热重载（冷/热分区）；`onboard` 交互向导（LLM→联网自测→QQ 扫码→管理员自动回填） |
| 运行时装配 | `src/runtime/`（`core` / `inbound` / `turn` / `reply` / `executor` / `cron` / `worker`） | 事件去重 → 防护三道闸 → 短期记忆/压缩 → 记忆检索 → 直答 / Planner → 内置五件套 + MCP → 分段回复；`maintenance_loop` 孤儿回收 + 遗忘扫描 |
| 规划推理 | `src/planner/mod.rs` | Plan-and-Execute + ReAct + Reflexion-lite；节点 ≤12、重规划 ≤2、终止四条件、同层并发 |
| 上下文记忆 | `src/context/*` | 7 段 token 预算、FTS5+向量双路 RRF 检索、遗忘评分（audit 可回滚）、Embedder（HTTP + 哈希兜底） |
| 多智能体 | `src/agent/mod.rs` | 星型 Supervisor/Worker、信封先落库、任务九态 CAS、lease 30s（心跳续租）、中断级联 DFS |
| 定时任务 | `src/cron.rs` | `at`/`every`/`cron` 三种调度 + heartbeat 巡检（`HEARTBEAT.md`） |
| 工具/MCP | `src/tools/*` | 统一 dispatch 六段流水线、Read≤4 并发 Write 串行、MCP stdio/HTTP 客户端（规范 2025-06-18）、命名空间 `mcp:<server>:<tool>` |
| 防护评测 | `src/guard/mod.rs`、`docs/eval-defense.md` | 限频、注入分类、URL SSRF 拦截、输出脱敏、熔断、管理员闸门 |

## 快速开始

最快路径是**一条命令 + 两次回车 + 一次扫码**，不用先写配置文件：

```bash
minibot onboard        # 配置向导：选模型 → 填/替换 API Key → 手机 QQ 扫二维码 → 存盘
minibot start          # 后台常驻（或 minibot run 前台跑）
```

向导会自动把**扫码人登记为管理员**（`guard.admin_openids`），所以 shell / `spawn_task` 这类工具开箱就对你有权限，不需要手抄 openid。

也可以走非交互路径（脚本 / CI）：

```bash
minibot config refresh                     # 生成全量默认值（保留已有值）
export MINIBOT_LLM_API_KEY=sk-xxx          # 或写进 config.toml: api_key = "${DEEPSEEK_API_KEY}"
export MINIBOT_QQ_APPID= / MINIBOT_QQ_APPSECRET=   # 扫码一次即可自动写入
minibot config check                       # 体检：逐字段报错，退出码 2 表示不可用
```

默认沙箱 `sandbox=true`；先在测试群/测试单聊验证。验证：`cargo test --lib`（83 个单测）；对 bot 发「你好」→ 回复；发「记住：我喜欢咖啡」→ 再问「我喜欢什么」→ 用记忆回答。

## 配置
### 数据目录

所有状态集中在一个 home 目录，**不再跟着 cwd 跑**（在哪个目录启动都一样）：

```
~/.minibot/                     # Windows: %USERPROFILE%\.minibot
├── config.toml                 # 配置（minibot onboard 生成）
├── minibot.db  (+wal/shm)      # 记忆 / 任务 / 审计 / 成本
├── logs/2026/11/23/          # 年/月/日 三级目录，内含 minibot/qq/llm/agent/cron/error.log
├── run/minibot.json|lock|stop  # 后台实例状态、启动锁、停止标志
├── sandbox/                    # 附件与 shell 工作目录（默认）
├── skills/                     # 技能根（目录制：<name>/SKILL.md）
└── skills-builtin/             # 内置技能层（第二层，可空）
```

覆盖顺序：`MINIBOT_HOME` 环境变量 > `%USERPROFILE%\.minibot`（Windows）/ `$HOME/.minibot`。

```bash
MINIBOT_HOME=/tmp/mb minibot config check   # 换个 home 跑测试实例，互不干扰
minibot status                              # 打印的路径就是真实生效路径
```


三套机制叠加，互不干扰（优先级 文件 < `${ENV}` < `MINIBOT_*`）：

| 机制 | 说明 |
| --- | --- |
| 全量默认值 | 缺字段就用内置默认，`minibot config refresh` 可把默认值写进文件当"文档" |
| `${VAR}` 占位符 | 任意字符串值可写 `${DEEPSEEK_API_KEY}`；**只在内存展开、绝不回写**，缺变量则 fail-fast 指出字段路径且不回显值 |
| `MINIBOT_*` 环境变量 | 容器/CI 覆盖：`MINIBOT_LLM_API_BASE`/`API_KEY`/`MODEL`、`MINIBOT_QQ_APPID`/`APPSECRET`、`MINIBOT_ADMIN_OPENIDS`、`MINIBOT_RATE_LIMIT` 等（完整清单在 `config.example.toml` 末尾） |

`config.example.toml` **覆盖全部字段**（含 `[log]` 分流、`[[mcp]]` trust 示例、人格遗忘阈值、`shell_allow_files`），
可直接照抄后填值；字段漂移由单测 `config::tests::example_config_covers_every_default_field` 兜住（漏字段即测试失败）。

命令：

```bash
minibot config check      # 解析 + 逐字段校验（不联网）；有错退出码 2，错误带 toml 行列号
minibot config show       # 打印生效值（${ENV} 已展开，密钥掩码，能看出最终到底用的是什么）
minibot config refresh    # 补齐新增默认值，保留现有值
minibot config reload     # 让运行中的进程立刻重读（平时 2s 内自动生效）
```

**热重载分区**（改完是否要重启，日志会直接告诉你）：

- `qq.msg_format` 覆盖**全部**非按钮出站文本：对话正文、附件失败提示、断电中断回执、
  `cron` 定时任务结果、`heartbeat` 通知、白名单拒绝提示、`ack_message` 回执；
  按钮卡片（工具确认）固定 markdown。改这项不用重启，下一条消息即生效。
- 立即生效：`qq.allow_from / ack_message / msg_format / media_dir`、`guard.admin_openids / rate_limit_per_min`、`agent.max_parallel_nodes / heartbeat_minutes`、`memory.*`（除 `db_path`）
- 需 `minibot restart`：`qq.app_id / app_secret / sandbox / intents / heartbeat_ms`、`llm.*`、`[[mcp]]`、`agent.max_subagents / max_read_concurrency`、`memory.db_path`、`guard.shell_allow_dirs`、`guard.shell_allow_files`

## 权限边界（四条硬规则）

| 规则 | 行为 | 出处 |
|---|---|---|
| 精确文件 ≠ 目录 | `guard.shell_allow_files` 只放行文件本身；同名路径变目录、或指向其子路径一律拒绝 | `src/tools/files.rs` `exact_file_allowed` |
| 权限随消息快照 | 入站消息入队时把当时有效的永久授权钉在 `msg_id`（`turn_grants` 表），之后 `revoke` / 新 `grant` 不追溯本轮 | `src/confirm.rs` `snapshot_turn` / `is_granted_at` |
| 硬边界不重试 | 越界错误带「换路径、换工具或改参数重试都不会成功」，避免模型绕行 | `src/error.rs` `BOUNDARY_NOTE` |
| 可撤销 | `revoke <tool>` / `revoke all` / `撤销` 撤销永久授权，回复给出条数 | `src/runtime/inbound.rs` 4.5 步 |
| 文件工具越界自动弹卡 | `read_file` / `write_file` / `edit_file` / `list_dir` 越界时**自动弹确认卡**（回复 `confirm <码>` 放行本会话 1 小时 / `grant file_access` 永久放行 / `cancel` 取消），确认后自动重跑原工具；`grant file_access` 后该用户可越过 `shell_allow_dirs`（shell 不受影响，仍限 `shell_allow_dirs`） | `src/tools/files.rs` `escalate_or_err` + `src/confirm.rs` `materialize_boundary` |
| MCP 按注解分级 | `readOnlyHint` 免确认；`destructiveHint` 首次确认，显式永久/前缀/`grant all` 授权后放行；`trust=read-only\|ask\|full`、`allow_tools`/`deny_tools` 在配置里一次定策略 | `src/tools/registry.rs` `plan_side_effect` + `src/confirm.rs` `needs_confirm_for` |
| 服务器级授权 | `grant mcp_<服务器>`（或卡片「➕ 允许整台服务器」）一次覆盖该服务器全部工具；`grant session <x>` 1 小时自动失效；`grant all` 一次放行全部需确认工具；`grants` 看清单 | `src/confirm.rs` `is_granted` / `grant_with_ttl` / `list_grants` |
| 免审批工具 | 定时任务（`cron_create` / `cron_list` / `cron_pause` / `cron_resume` / `cron_delete` / `cron_run`）、多 Agent 协同（`spawn_task` / `send_to_agent` / `interrupt_agent` / `read_agent_inbox`）、`remember` / `recall` / `send_file`（给用户发附件/图片/语音）执行前不弹确认卡；多 Agent 工具仍受 admin 白名单约束，`shell` / 文件写 / MCP 破坏性工具仍需审批 | `src/guard/policy.rs` `APPROVAL_FREE_TOOLS` |

轮次快照随消息保留期清理（`msg_retention_days + 1` 天）。

**MCP 授权语法（回复即可）**：`grant mcp_gh` 整台服务器永久放行｜`grant session mcp_gh_` 会话级（1h）｜
`grant <完整工具名>` 单个｜`revoke mcp_gh` / `revoke all` 撤销。一台 40 个工具的服务器现在最多弹一次卡片。

这些值是装配期固化进 TokenManager / LlmClient / Embedder / Registry / Db 的，热换会半新半旧——所以只提示、不硬改。

**fail-open**：新文件写坏了（语法错/校验不过），日志给诊断后**继续用旧配置跑**，线上 bot 不会因为一次手滑的编辑掉线。

## 人格灵魂（SOUL.md / USER.md）

人格不是硬编码，是家门口的三份 Markdown：改文件下一轮对话即生效，不用重启。

| 文件 | 作用 | 上限 |
| --- | --- | --- |
| `~/.minibot/SOUL.md` | 人格内核：说话方式、立场、禁止事项 | 3000 字 |
| `~/.minibot/USER.md` | 用户画像：称呼、偏好、长期事实 | 1500 字 |
| `~/.minibot/persona/<name>.md` | 角色人格，`spawn_task` 传 `persona` 选用 | 3000 字 |

- **首次启动自动写模板**，只补不覆盖；模板内容未改则**整段不注入**（不占 token，也不让模型误以为有额外指令）。
- **装配顺序固定**：身份/回复协议/工具观 → `## 人格内核` → `## 用户画像` → `## 工作风格`（仅子 Agent）。硬规则永远在前，人格只影响语气与关注点。
- **子 Agent 人格**：`spawn_task(persona: "analyst")` 指定角色文件；不指定则用 `persona/worker.md`，再回落 `SOUL.md`。
- **演化（Dream）**：蒸馏出的 `kind=soul` 条目追加到 `SOUL.md` 的 `## Learned Rules`，`kind=pref` 追加到 `USER.md` 的 `## 稳定偏好`，每行带 `<!-- reviewed: 时间戳 -->`。
  - 护栏：单轮 ≤5 条、单文件 ≤8000 字、完全重复跳过、疑似凭据（`sk-`/`app_secret`/24 位以上十六进制）拒写、只追加不动既有小节。
  - 版本化：首次写入时对 `<home>` 做 `git init`，每轮演化一次提交，`git -C ~/.minibot log -- SOUL.md` 可审计，`git checkout -- SOUL.md` 单文件回滚。

- **遗忘（自动降权 / 删除）**：Dream 每轮按 `reviewed` 时间戳给规则算年龄。
  - 未被引用且超过 `memory.persona_forget_days`（默认 90 天）→ 从 `## Learned Rules` 移到 `## Forgotten Rules`，**不再进 system prompt**，也不自动复活（要恢复得手工移回）。
  - 在 `## Forgotten Rules` 里再超过 `memory.persona_drop_days`（默认 180 天）→ 整条删除。
  - 「被引用」判据：同内容在 `memories` 表中 `access_count > 0` 或 `last_access_ts` 在降权窗口内 → 刷新 `reviewed` 到今天，永不过期。
  - 阈值可热改（`persona_forget_days` / `persona_drop_days` 属于热区），改完下一轮 Dream 生效。

自检三行：

```bash
head -3 ~/.minibot/SOUL.md                       # 模板已生成
minibot logs -s agent -n 30 | grep 人格已装配      # 每轮装配留痕（soul_chars/user_chars）
git -C ~/.minibot log --oneline -- SOUL.md        # 演化历史
```

## 后台运行与服务化

前台（`cargo run` / `minibot run`）吃终端，Ctrl-C 停。要让 bot 常驻（关终端不死）用三形态中的后两种——与 nanobot `gateway --background` 同构：

```bash
cargo build --release
./target/release/minibot.exe start        # 后台启动，立刻返回
./target/release/minibot.exe status       # pid / 启动时间 / 配置 / 日志
./target/release/minibot.exe logs -n 100  # 看最近日志（默认跟随，Ctrl-C 退出）
./target/release/minibot.exe stop         # 优雅停止（默认等 20s，超时强杀进程树）
./target/release/minibot.exe restart      # stop + start
./target/release/minibot.exe cleanup      # 进程已死但状态文件残留时清理
```

登录自启（OS 级常驻，不自造守护进程）：

```bash
./target/release/minibot.exe install-service --dry-run   # 先预览要做什么
./target/release/minibot.exe install-service             # Windows: schtasks ONLOGON + wscript 隐藏窗口
./target/release/minibot.exe uninstall-service
```

- **Windows**：生成 `run/minibot-launch.vbs`（`sh.Run ..., 0, False` 隐藏窗口拉起 `minibot start`），并复制一份到当前用户的「启动」文件夹 `%APPDATA%\Microsoft\Windows\Start Menu\Programs\Startup\<name>.vbs`——**不需要管理员权限**（`schtasks /SC ONLOGON` 会因拒绝访问失败）。登录即自动启动，重复触发幂等（`start` 发现已有实例直接返回）；卸载删自启副本 + 留档脚本 + 残留同名计划任务。
- **Linux**：写 `~/.config/systemd/user/minibot.service`（`After=network-online.target`、`Restart=on-failure`、`RestartSec=5`），随后 `daemon-reload`→`enable`→`restart`。
- **机制**：`run/minibot.json` 记录 `pid/started_at/exe/config/command/log_path`（原子写，兼防 PID 复用误杀）；`run/minibot.lock` 用 `create_new` 抢占，持有者已死自动回收；后台子进程 `Windows=CREATE_NO_WINDOW|CREATE_NEW_PROCESS_GROUP`、`POSIX=process_group(0)`，标准流指向 NUL（日志由 tracing 自己写 `logs/<YYYY>/<MM>/<DD>/minibot.log`，panic 由 hook 落同一文件）。
- **单实例**：后台实例在跑时前台 `run` 会直接拒绝（退出码 3），避免双实例抢同一条 WS 与同一份数据库；自启脚本走 `start`，同样是幂等的。
- **验证过的实机路径**：`start`（pid 落盘）→ 前台重复启动 exit 3 → `restart`（新 pid）→ `stop` 1.3s 优雅退出并清理 state → `wscript <启动文件夹副本>` 拉起且 status 可见 → 再次 `wscript` 仍单实例 → `uninstall-service` 清干净。

### 自我重启

agent 可以重启自己（`restart_self` 工具，admin-only + 确认）：

1. 拉一个**脱离进程树**的 `minibot restart` 助手（`DETACHED_PROCESS`/新进程组），否则 `taskkill /T` 会把它一起杀掉；
2. 1.2 秒后写自己的停止标志（`<home>/run/minibot.stop`），守护循环优雅退场，回复能先发到 QQ；
3. 助手等旧 pid 消失 → 清理 state → 用相同参数 `start`，pid 换新、会话重新 READY。

实测（`pid 9472 → 24812`，`session` 重新建立）。给一次永久授权后，agent 改完配置/代码可自助生效：
`grant restart_self`。

## 跨平台（Windows / Linux）

同一份源码两平台等价能力，差异只在「脱离方式」和「登录自启」两处：

| 能力 | Windows | Linux |
|---|---|---|
| 后台脱离 | `CREATE_NO_WINDOW \| CREATE_NEW_PROCESS_GROUP` | `process_group(0)`（setsid 等价） |
| 优雅停止 | 写 `~/.minibot/run/minibot.stop` → 超时 `taskkill /PID <pid> /T /F` | 同左 → 超时 `kill -9 <pid>` |
| 进程身份校验 | `tasklist /FI "PID eq N"` + 镜像名 | `/proc/<pid>/comm` 比对镜像名（15 字符截断） |
| 登录自启 | 启动文件夹 `%APPDATA%\...\Startup\minibot.vbs`（免管理员） | `~/.config/systemd/user/minibot.service`（`systemctl --user enable`） |
| 外部命令报错 | 按 OEM 代码页解码（GBK） | UTF-8 |

**Linux 实机验证记录**（WSL2 Kali，x86_64-unknown-linux-gnu，`cargo build --release`）：

```
cargo test --lib --release   →  86 passed; 0 failed
cargo build --release        →  0 warning
./minibot --version          →  minibot 0.1.0 （linux / x86_64）
./minibot config check       →  逐字段报错，默认值全部落在 ~/.minibot 下
               config show   →  db_path=/home/u/.minibot/minibot.db / shell_allow_dirs=[/home/u/.minibot/sandbox] ...
               start/status  →  已在后台启动（pid=338671）；status 显示 pid/平台/配置/可执行/日志
               stop          →  已优雅停止（pid=338671，用时 <15s），run/minibot.json 被清理
强杀路径（伪造 state 指向 sleep 300，--timeout 1） → 已强制停止（pid=338735，优雅超时 1s），sleep 收到 SIGKILL
install-service               →  systemd user unit 写入并 enabled；uninstall-service 清理干净
onboard（非 TTY）              →  打印「非交互环境，跳过向导」+ 环境变量指引，不阻塞
```

Linux 上没有 systemd 的环境（容器、精简发行版）用 `minibot logs -f` + 前台 `run` 即可，`start/stop`
依赖的只是 `kill` 与 `/proc`，不依赖 init 系统。

跨平台构建：

```bash
cargo build --release          # 本机（Windows 出 .exe，Linux 出 ELF）
# 或在 Linux 上（SQLite 走 bundled，无需系统 sqlite3 头文件）
cargo test --lib --release && cargo build --release
```

## Skill（技能）

技能 = Markdown 指令包，**目录制**（nanobot `skills/<name>/SKILL.md` 同款），按需渐进加载：

布局（默认根 `<home>/skills` = `~/.minibot/skills`，`MINIBOT_SKILLS_DIR` 可覆盖）：

```
~/.minibot/skills/
├── daily-report/
│   └── SKILL.md          # 一个技能一个目录；扁平 *.md 不再识别
└── learned/
    └── SKILL.md          # Dream 自动归纳的可复用经验（agent 自己维护）
```

`SKILL.md` 格式：`---` frontmatter + Markdown 正文

```markdown
---
name: daily-report
description: 汇总昨天的群消息生成日报
always: false
requires:
  bins: [git]
  env: [GITHUB_TOKEN]
---

1. 读 memory 里昨天的对话摘要……
2. 按「完成 / 进行中 / 阻塞」分组……
```

四条装配规则（直答与 planner 两条路径都生效）：

1. **`always: true`** → 全文每轮常驻 system prompt `# Active Skills` 段。
2. **其余技能** → `# Skills` 段只列一行摘要（名字 — 描述 — 目录 — 来源），模型判断相关后
   调 **`skill` 工具按名字取全文**（不必也不要 `read_file` 猜路径；技能目录已自动并入文件沙箱可读根）。
3. **显式调用 `$技能名`** → 当轮该技能全文直接注入（`[Active Skills — 本轮显式调用，必须遵循]`），
   不依赖模型自己判断。`always` 技能已在常驻段，不重复注入。
4. **依赖门控**：`requires.bins` / `requires.env` 缺一样就不进清单（`skills.check_requirements = false`
   可关掉，改为列出并标注缺失）。`agent.disabled_skills = ["x","y"]` 按目录名禁用。

分层与热生效：`<home>/skills`（workspace，优先级高）→ `<home>/skills-builtin`（内置层，同名被 workspace 覆盖）；
**每轮重新扫描目录**，改文件 / 加目录 / `skill_save` 落盘下一轮即生效，无需重启。解析失败只 warn 跳过。

两个写入口：

| 入口 | 说明 |
| --- | --- |
| `skill_save` 工具 | 模型自己写技能（`name` + `description` + `body` + `always`），落 `<skills>/<name>/SKILL.md`（原子写）。admin-only，走确认链 |
| Dream 演化 | 对话里归纳出 `kind=skill` 的条目 → 追加进 `<skills>/learned/SKILL.md`（去重、每次 ≤5 条） |

## 供应商与协议（两个字段，别混）

- `[llm].provider` = **供应商名**，自由文本（`openai` / `deepseek` / `qwen` / `anthropic` / `gemini` / 自建名…）。只用于显示与「推断默认协议」；写错不影响运行，未知名字按 chat 处理。
- `[llm].protocol` = **线协议**，决定请求体和响应长什么样：`chat`（OpenAI Chat Completions）/ `responses` / `anthropic` / `gemini`。留空 = 按 `provider` + `model` 推断。

所以「另一家供应商但也支持 Responses」= 直接写供应商名 + `protocol = "responses"`，**不需要写新适配器**：

```toml
[llm]
provider = "my-vendor"        # 供应商名，随便写，只当标签
protocol = "responses"        # 关键：走 Responses 协议
api_base = "https://my-vendor.example.com/v1"
api_key  = "${MY_VENDOR_KEY}"
model    = "my-model"
```

同理，某家只提供 Anthropic Messages 形态（不是 OpenAI 兼容），写 `protocol = "anthropic"` 即可；`api_version` 管 `anthropic-version` 头。

| protocol | 端点 | 鉴权 | 图片 | json_mode | 工具 | 默认 api_base |
| --- | --- | --- | --- | --- | --- | --- |
| `chat`（默认） | `{api_base}/chat/completions` | `Authorization: Bearer` | ✅ | ✅ `response_format` | ✅ | 无（必填，填网关地址） |
| `responses` | `{api_base\|官方}/responses` | `Authorization: Bearer` | ✅ `input_image` | ✅ `text.format` | ✅ `function_call` + `function_call_output` | `https://api.openai.com/v1` |
| `anthropic` | `{api_base\|官方}/messages` | `x-api-key` + `anthropic-version` | ✅ base64 块 | ⚠️ 走 system 指令 | ✅ `input_schema` | `https://api.anthropic.com/v1` |
| `gemini` | `{api_base\|官方}/models/{model}:generateContent` | `x-goog-api-key` | ✅ `inlineData` | ✅ `responseMimeType` | ✅ `functionDeclarations` | `https://generativelanguage.googleapis.com/v1beta` |

协议与供应商的对应关系（`protocol` 留空时的推断规则）：`anthropic`/`claude` → `anthropic`；`gemini`/`google`/`vertex` → `gemini`；`responses`/`openai-responses` → `responses`；**其余全部 → `chat`**（DeepSeek / Moonshot / 智谱 / 通义 / OpenRouter / Ollama / vLLM / LM Studio / xAI / Groq / Together / Fireworks / SiliconFlow 都是这个口径）。

`chat` 协议的别名：`openai` / `chat-completions` / `completions` / `openai-chat`。`protocol` 留空与写 `chat` 等价。

### 已内置特判：讯飞星辰 MaaS（星火）

`provider` 写 `xfyun`（别名 `xf` / `iflytek` / `spark` / `xinghuo`）即自动套用星火的全部怪癖；`api_base` 留空走官方默认，两套协议前缀不同已分别内置。**规则按供应商判、不枚举型号**——控制台上架或下架型号都不用改程序：

```toml
[llm]
provider = "xfyun"
protocol = ""                       # chat → https://maas-api.cn-huabei-1.xf-yun.com/v2/chat/completions
api_key  = "${XFYUN_API_KEY}"       # ak- 开头，控制台「APIKEY 管理」
model    = "spark-x2.6"             # 填控制台上架的任何型号；代码不枚举型号
reasoning = "medium"                # 星火只认 thinking.type，档位自动折成 enabled/disabled
# 要用 Responses 协议（/v1/responses，支持 text.format=json_object 与 reasoning.effort）：
# protocol = "responses"
```

| 星火差异 | 我们怎么处理 |
| --- | --- |
| `temperature` 只认固定值 `1` | 星火模型**不发** temperature |
| `max_tokens` 已废弃 | 星火模型自动改发 `max_completion_tokens` |
| 思考开关是 `{"thinking":{"type":"enabled\|disabled\|auto"}}` | 识别为原生开关，**不发** `reasoning_effort` |
| chat 的 `content` 只支持 text 分片（不收图片） | `caps.images=false`，图片自动剥成文字占位 |
| chat 没有 `response_format` | `caps.json_mode=false`，JSON 靠提示词约束 |
| 业务错误用 HTTP 200 + 顶层 `code`/`message` | 解析时检测 `code != 0` 并转成 `llm http` 错误（不再误报「空回复」） |
| responses 的 `reasoning` 只认 `effort` | 不发 `summary`，也不发 `include: reasoning.encrypted_content` |

### 型号无关：三个逃生门（`token_field` / `thinking` / `temperature_policy`）

型号名一律不写进代码——供应商随时上架、下架、改名。规则按**供应商契约**判（星火整族都是「用
`max_completion_tokens`、不收温度、思考走 `thinking.type`」），需要纠偏时改配置即可：

| 配置 | 留空（自动） | 可填值 | 用途 |
| --- | --- | --- | --- |
| `token_field` | 星火整族 `max_completion_tokens`，其余 `max_tokens` | `max_tokens` / `max_completion_tokens` | 供应商换了预算字段名 |
| `thinking` | 星火 → `thinking_type`；Kimi/GLM/MiMo → `thinking_type`；Qwen3.5+ → `enable_thinking`；其余 → `effort` | `thinking_type` / `enable_thinking` / `effort` / `none` | 新型号换了思考开关形态，或要彻底不发思考参数 |
| `temperature_policy` | 星火与推理模型（gpt-5/o 系/Kimi K3）不发 | `on` / `off` | 供应商改口允许/禁止温度 |

`config check` 会拦住写错的值（`llm.token_field: 不认识：tokens（可选 max_tokens / max_completion_tokens，或留空=自动）`）。

### 协议选不准怎么办：自动推断 + 回退 + 熔断

三层兜底，全部自动，不需要人工踩一遍坑：

1. **按模型推断**（`protocol` 留空时）：OpenAI 系供应商 + 模型名是 `gpt-5` / `gpt-6` / `o1` / `o3` / `o4` 段 → 走 `responses`。这类推理模型在 Chat Completions 上缺 reasoning 回放，工具调用也更容易被拒。别家供应商（DeepSeek 等）同名模型不做推断。
2. **按回退换协议**：请求被判「形态不对」——HTTP **400 / 404 / 405 / 415 / 422**——就按 `[llm].protocol_fallback` 顺序换下一个协议重试；主协议是 `responses` 时自动补 `chat` 兜底。网络故障、401/403、429、5xx 不换协议（换也没用，直接上抛）。
3. **按协议熔断**：同一「供应商 + api_base + 协议」连续失败 2 次，该协议跳过 300s（`src/llm/circuit.rs`），下一次发言不再先撞一遍已知不通的端点；一次成功即清零。

```toml
[llm]
provider = "my-vendor"
protocol = "responses"
protocol_fallback = ["chat"]   # 网关只认 Chat Completions 时的逃生门
```

看日志确认走了哪条：`minibot logs --stream llm -n 50`，`LLM 供应商适配器就绪 … protocols = responses → chat` 是启动时的链，`协议被拒，换下一个协议重试 … protocol=responses status=404` 是运行期降级。

新增一种**协议**才需要动代码：在 `src/llm/provider/` 加一个文件实现 `Provider`（`name` / `caps` / `default_base` / `prepare` / `parse`），在 `mod.rs` 的 `PROTOCOLS` 与 `for_protocol` 各加一行。新增一家**供应商**只填配置。

## 思考强度（[llm].reasoning / reasoning_small）

不同供应商把「想多久」叫不同名字。minibot 统一成一个字段，适配器负责翻译：

```toml
[llm]
reasoning = ""            # 留空 = 不发任何思考参数，交给供应商默认
# reasoning = "high"      # 档位（各协议可用档位见下表）
# reasoning = "8192"      # 直接给预算 tokens（anthropic / gemini 精确生效）
reasoning_small = ""      # 小模型档（摘要 / 蒸馏 / 分类）；留空 = 跟 reasoning
# reasoning_small = "off" # 常见推荐：小模型别思考
```

**可用档位随协议收窄**（不在表里的值 `config check` 直接报错，不会等上游 400）：

| 协议 | 可用档位 |
| --- | --- |
| `chat`（openai 兼容族） | `off` / `minimal` / `low` / `medium` / `high` / `xhigh` / `max`（具体字面量按供应商重映射，见下） |
| `responses` | `off` / `minimal` / `low` / `medium` / `high` / `xhigh` |
| `anthropic` | `off` / `low` / `medium` / `high` / `adaptive` |
| `gemini` | `off` / `low` / `medium` / `high` |
| 任意协议 | 纯数字 = 预算 tokens（100 以内会当档位，上限 100000） |

**各协议落到哪**：

| 取值 | chat | responses | anthropic | gemini |
| --- | --- | --- | --- | --- |
| 留空 | 不发 | 不发 | 不发 | 不发 |
| `off` | 不发 `reasoning_effort`（原生开关模型发 disabled） | `effort:"none"` | 新 Claude → `thinking:disabled`；老模型不发 | `thinkingBudget:0` |
| `low` / `medium` / `high` | `reasoning_effort` | `reasoning.effort` | `budget_tokens` 1024 / 4096 / 16384 | `thinkingBudget` 同值 |
| `xhigh` / `max` | `reasoning_effort` | `reasoning.effort` | — | — |
| `adaptive` | 按 `high` 发 | 按 `high` 发 | `thinking:adaptive` + `output_config.effort` | 不写 thinkingConfig（模型自决） |
| 数字 `N` | `high` | `high` | `budget_tokens:N` | `thinkingBudget:N` |

**模型特例（适配器自动处理，不用配）**：

1. **原生思考开关**：Kimi（`kimi*` / `moonshot*`）、GLM（`glm-4.6+`）、小米（`mimo*`）用
   `{"thinking":{"type":"enabled|disabled"}}`；Qwen3.5/3.6/3.7 用 `{"enable_thinking":bool}`。
   这两类模型**不再额外发 `reasoning_effort`**——同时发会被上游拒。
2. **温度**：`gpt-5*` / `o1` / `o3` / `o4` / `kimi-k3` 不收自定义 `temperature`（自动删）；
   `gpt-6` 只在 `off` 时才允许温度。其它模型保留原温度。
3. **供应商词表别名**：DashScope（`dashscope` / `qwen` / `aliyun`）把 `minimal` 发成
   `minimum`（它不认 `minimal`，会 400）；DeepSeek 把 `minimal` 发成 `low`。
4. **Anthropic 版本分档**：`opus ≥ 4.7`、`sonnet/fable/mythos ≥ 5.0` 走 `thinking:adaptive`
   + `output_config.effort`（这些模型删掉了手动预算）；`opus/sonnet ≥ 5.0` 支持显式
   `thinking:disabled`；其余模型用 `budget_tokens`，并把 `max_tokens` 抬到 `budget + 4096`、
   `temperature` 强制 `1`。
5. **responses 回放**：带思考时自动加 `include: ["reasoning.encrypted_content"]`，
   多轮工具调用可复用思考内容。

`minibot config check` 会校验两个字段：不认识的值报 `llm.reasoning`，协议不支持的档位报
「协议 chat 不接受档位 adaptive（可选 …）」。

## 直答工具预算（max_direct_tool_rounds）

直答路径可以多轮调用工具（查时间、读文件、跑命令、搜网页……）。预算由
`[agent] max_direct_tool_rounds` 控制，默认 **200**（与 nanobot 的
`agents.defaults.max_tool_iterations` 对齐），改了即时生效。

到顶不是硬报错，而是转入**无工具收尾**（nanobot `_try_finalize_after_max_iterations` 同款）：

1. 最后一次请求把 `tools` 摘掉——物理上不允许模型再请求工具；
2. 提示它「仅根据以上对话与工具结果给终答，说明做了什么/还剩什么/下一步」；
3. 这次答复有效就用它当最终回复；仍无效则把已产出的片段接上兜底说明
   「（已达到本轮工具调用上限 N 次，任务可能尚未完成，建议拆成更小的步骤再试。）」。

`cargo test --test direct_rounds` 是端到端证据：mock LLM 永远请求工具，断言恰好 3 次请求
（2 轮工具 + 1 次收尾）、收尾请求体**没有** `tools` 字段、最终回复带兜底文案。

## 定时任务与 Heartbeat

- **cron**：对 bot 说「每天早上 9 点提醒我…」→ 模型调 `cron_create`（支持 `at` 一次性 / `every` 间隔 / `cron` 表达式），到点自动执行并把结果回投原会话。管理：`cron_list` / `cron_pause` / `cron_resume` / `cron_delete` / `cron_run`（跨会话操作需 admin，`heartbeat` 任务受保护）。停机错过的任务不补跑。
- **heartbeat**：编辑工作目录下 `HEARTBEAT.md` 的 `## Active Tasks` 段写下巡检任务（间隔 `[agent] heartbeat_minutes`，默认 30 分钟）。bot 定期读取并执行，结果先经「值得通知」评估（fail-closed），只有值得打扰你的才推送到最近活跃会话——监控类用 heartbeat（只报异常），提醒类用 cron（到点必发）。

## 断电与崩溃恢复

| 资产 | 断电后果 | 谁负责恢复 |
|---|---|---|
| `minibot.db`（WAL + `synchronous=FULL`） | 已提交事务不丢；未提交整体回滚，结构完好 | SQLite 打开时自动回放/丢弃半截事务 |
| 正在生成的回复 | 丢失，用户收不到 | 启动自愈：检测「用户消息在库、助手没回」→ 发一条回执提示重发（24h 内、最多 3 个会话，落一条 assistant 记录防重复打扰） |
| 子 Agent 任务 | 停在 `Running/Dispatched` | 启动即 `reap_orphans`（`LEASE_TTL=30s`）→ 标 `Orphaned`，不自动续跑 |
| cron 任务 | 停机期间到点 | 启动后按 `next_run_ms<=now` **补跑一次**，然后从当前时间推进 |
| `run/minibot.json` | 原子替换（temp + rename），无删除窗口 | `start` 幂等重建；`status` 最坏只说「未运行」 |
| `run/minibot.lock` | 残留 | 锁内 PID 已死 → 回收重试 |
| 登录自启 | — | Windows 启动文件夹 VBS / `~/.config/systemd/user/minibot.service`（含 `Restart=on-failure`） |

断电后自检三行：

```bash
python -c "import sqlite3;print(sqlite3.connect(r'$HOME/.minibot/minibot.db').execute('PRAGMA integrity_check').fetchone()[0])"   # 期望 ok
minibot status                                                                                                                    # 期望 pid + 配置/日志路径
grep -E "reap_orphans|RESUMED|从未收到心跳 ACK" "$HOME/.minibot/logs/$(date -u +%Y/%m/%d)/minibot.log" | tail -5
```

## 日志排错

按模块分流成多个文件，**一天一个目录**（UTC 日期）：`<home>/logs/<YYYY>/<MM>/<DD>/<流>.log`。一天一个目录的好处是排障只翻当天、清理整目录删、归档整目录压。

| 文件（在 `logs/2026/11/23/` 下） | 收什么 |
| --- | --- |
| `minibot.log` | 主日志：未归类模块 + 第三方 crate（`service`/`hotcfg`/`store`/`skills`…） |
| `qq.log` | `minibot::qq::*`：token / api / gateway / bind |
| `llm.log` | `minibot::llm::*`：请求、回复、HTTP 失败全文、空回复重试与响应原文留痕；HTTP 4xx 附请求指纹（角色序列/字符数/图片数） |
| `llm.max_prompt_chars` | 工具循环提示词字符预算（默认 80000），超限自动成组丢弃最旧工具轮，防上游 400 |
| `agent.log` | `runtime` / `agent` / `tools` / `planner` / `memory`：路由决策、工具耗时、子 Agent |
| `cron.log` | `cron` / `heartbeat` |
| `error.log` | **跨模块 WARN/ERROR**（唯一双写流，排障第一跳） |
| `minibot.out.log` | 后台子进程 / 自重启助手的 stdout（在 `logs/` 根，不按天） |

```bash
minibot logs                       # 默认 error 流（最近 50 行，跟随）
minibot logs --stream qq -n 200    # QQ 流
minibot logs --stream agent -f     # 跟子 Agent / 工具
minibot logs --stream all -n 100   # 按时间戳归并当日各流（不支持 --follow）
```

- **级别**：`[log] level` 作全局地板（`RUST_LOG` 写成裸级别时以其为准）；`[log.streams]` 按流覆盖，默认 `main/qq/llm/agent=debug`、`cron=info`；`[log].error_level` 决定 `error.log` 门槛（默认 `warn`）。
- **保留与归档**：`[log].keep_days`（默认 14）天后那一天目录被整个删掉（空的月/年目录顺手清掉）；`[log].gz_after_days`（默认 3）天后目录内文件逐个压成 `.log.gz`（读历史：`gzip -dc <home>/logs/2026/11/10/qq.log.gz | less`）。归档由后台任务每小时扫一次。
- **告警折叠**：`[log].dedupe_window_secs`（默认 60，0=关闭）内同一 `target + 级别` 的 WARN/ERROR 只写首条，其余计数；每 30s 由 `minibot::dedup` 在主日志里汇总一条「折叠了 N 条」。心跳/重连这类噪声不再刷屏，且 `error.log` 与各流各自一致折叠。
- **级别可热改**：改 `[log].level` / `[log.streams].<流>` 或折叠窗口，2s 内生效（不用重启）——热重载日志里会写「配置已热重载：立即生效 [log.streams.qq]」。
- **没改级别却看不到某行**：先看该流的级别（`[log.streams]` 默认 main/qq/llm/agent=debug、cron=info），再看是否被折叠（`minibot logs --stream main | grep dedup`）。
- **逃生门**：`[log] split = false` 回到单文件 `minibot.log`，一行配置即可回滚（此时按流级别不生效，`config check` 会给警告）。
- **后台模式**：只装文件层（stdout 已落 `minibot.out.log`），panic 经 hook 落 `minibot.log` 与 `error.log`。
- **持久化排查数据**：`route_log`/`cost_ledger`/`tool_calls`/`audit` 表（`sqlite3 <home>/minibot.db "select * from audit order by ts desc limit 20"`）。

## 设计文档

- `dist/DESIGN-NOTES.md` — 8 位专家设计定案 + QQ API v2 官方事实核对。
- `docs/eval-defense.md` — 防护与评测矩阵。
- `docs/tools-mcp.md` — 工具注册与 MCP 接入手册。
- `docs/qq-bot-docs/` — QQ 官方 wiki 镜像（207 篇，agent-qqbot / newfeature / develop 分卷）。