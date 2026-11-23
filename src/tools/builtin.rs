//! 内置工具注册中心：所有 builtin 工具集中在此文件注册。
//!
//! 添加一个新工具 = 只改本文件一处（`tool!` 一行宏 + 闭包体），无需再动 runtime.rs：
//! - 简单工具：直接在 `register_all` 里用 `tool!` 宏（闭包体 + schema + 副作用级别一次声明）；
//! - 复杂工具（如文件四件套）：实现在自己的模块（`files.rs`）写成纯 async 函数，
//!   本文件用 `tool!` 宏一行注册；
//! - MCP 工具：`[[mcp]]` 配置块由 `register_all` 末尾统一接入，纯配置零代码
//!   （桥接闭包在 registry.rs `register_mcp_tools` 里用 `SimpleTool` 生成）。

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use serde_json::{Value, json};

use crate::agent::{AgentEnvelope, DispatchPayload, EnvelopeKind, Supervisor};
use crate::config::Config;
use crate::context::embedder::Embedder;
use crate::context::store::MemoryStore;
use crate::error::{AppError, AppResult};
use crate::guard::{Guard, Verdict};
use crate::qq::QqApi;
use crate::store::db::Db;
use crate::tools::files::{self, FsRoots};
use crate::tools::mcp_pool::{McpPool, set_pool};
use crate::tools::registry::{Registry, SideEffect, Tool, ToolDef};

pub const FETCH_MAX_CHARS: usize = 20_000;
pub const SHELL_TIMEOUT_SECS: u64 = 30;
pub const SHELL_OUT_MAX_CHARS: usize = 4_000;

/// 子任务/信封 msg_id 去重序号。
static AGENT_SEQ: AtomicU64 = AtomicU64::new(0);

/// 闭包式工具：把 `Fn(Value) -> Future<AppResult<Value>>` 包成 Tool。
/// 配合 `tool!` 宏，新增工具不再需要手写 struct + impl Tool 样板。
pub struct SimpleTool<F>(pub F)
where
    F: Fn(Value) -> std::pin::Pin<Box<dyn std::future::Future<Output = AppResult<Value>> + Send>>
        + Send
        + Sync;

impl<F> Tool for SimpleTool<F>
where
    F: Fn(Value) -> std::pin::Pin<Box<dyn std::future::Future<Output = AppResult<Value>> + Send>>
        + Send
        + Sync,
{
    fn run(
        &self,
        args: Value,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = AppResult<Value>> + Send + '_>> {
        Box::pin((self.0)(args))
    }
}

/// 声明式注册宏：一行完成 ToolDef + 实现。
/// `deps = [名字 = 表达式, ...]` 把共享依赖先克隆到闭包外，闭包内每次调用再 clone（满足 Fn 多次调用）。
macro_rules! tool {
    ($reg:expr, $name:literal, $desc:literal, $side:expr, $timeout:expr, $schema:expr,
     deps = [$($dep:ident = $dep_e:expr),*] , |$args:ident| $body:block) => {
        {
            $(let $dep = $dep_e;)*
            $reg.register(
                ToolDef {
                    name: $name.into(),
                    description: $desc.into(),
                    input_schema: $schema,
                    side_effect: $side,
                    timeout_secs: $timeout,
                },
                Box::new(SimpleTool(move |$args: Value| {
                    $(let $dep = $dep.clone();)*
                    std::boxed::Box::pin(async move $body)
                })),
            )
        }?;
    };
}

/// builtin 工具的共享依赖。
pub struct BuiltinDeps {
    pub db: Arc<Db>,
    pub embedder: Arc<Embedder>,
    pub cfg: Arc<Config>,
    /// QQ OpenAPI（recall_message 撤回等直连 API 的工具用）。
    pub api: Arc<QqApi>,
    /// 多 Agent 总线（spawn_task/send_to_agent/interrupt_agent/read_agent_inbox 用）。
    pub supervisor: Arc<Supervisor>,
}

/// 注册全部 builtin 工具 + 接入 MCP 配置。新增工具只改本函数。
pub async fn register_all(reg: &mut Registry, d: &BuiltinDeps) -> AppResult<()> {
    let db = d.db.clone();
    let embedder = d.embedder.clone();
    let cfg = d.cfg.clone();
    let api = d.api.clone();
    let supervisor = d.supervisor.clone();

    // ── time_now ──
    tool!(
        reg,
        "time_now",
        "获取当前时间（unix 毫秒时间戳）",
        SideEffect::Read,
        None,
        json!({"type":"object","properties":{}}),
        deps = [],
        |_args| { Ok(Value::String(format!("unix_ms={}", Db::now_ms()))) }
    );

    // ── web_fetch ──
    tool!(
        reg,
        "web_fetch",
        "抓取一个网页的文本内容（http/https，会被 SSRF 防护拦截内网地址）",
        SideEffect::Read,
        None,
        json!({
            "type":"object",
            "required":["url"],
            "properties":{"url":{"type":"string","description":"完整 URL"}}
        }),
        deps = [],
        |args| {
            let url = args
                .get("url")
                .and_then(Value::as_str)
                .ok_or_else(|| AppError::ParamError("缺少 url 参数".into()))?
                .to_string();
            if matches!(Guard::check_http_url(&url), Verdict::Deny) {
                return Err(AppError::GuardDeny(format!("URL 被防护拒绝: {url}")));
            }
            let resp = reqwest::Client::new()
                .get(&url)
                .timeout(Duration::from_secs(20))
                .send()
                .await
                .map_err(AppError::io_msg)?;
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            Ok(Value::String(format!(
                "[{status}] {}",
                body.chars().take(FETCH_MAX_CHARS).collect::<String>()
            )))
        }
    );

    // ── remember ──
    tool!(
        reg,
        "remember",
        "把一条事实/偏好写入长期记忆（对话结束依然记得）",
        SideEffect::Write,
        None,
        json!({
            "type":"object",
            "required":["content"],
            "properties":{
                "content":{"type":"string","description":"要记住的内容"},
                "kind":{"type":"string","enum":["fact","pref","skill","event"]},
                "importance":{"type":"number","description":"0.0-1.0，越高越不容易被遗忘"}
            }
        }),
        deps = [db = db.clone(), embedder = embedder.clone()],
        |args| {
            let content = args
                .get("content")
                .and_then(Value::as_str)
                .ok_or_else(|| AppError::ParamError("缺少 content 参数".into()))?
                .to_string();
            let importance = args
                .get("importance")
                .and_then(Value::as_f64)
                .unwrap_or(0.6) as f32;
            let kind = args
                .get("kind")
                .and_then(Value::as_str)
                .unwrap_or("fact")
                .to_string();
            let emb = embedder
                .embed(&content)
                .await
                .map_err(AppError::io_msg)
                .ok();
            let id = MemoryStore::new(&db)
                .add(
                    "global",
                    "",
                    "",
                    &kind,
                    &content,
                    "",
                    emb.as_ref(),
                    importance,
                    "tool:remember",
                )
                .map_err(AppError::db)?;
            Ok(Value::String(format!("已记住（memory id={id}）")))
        }
    );

    // ── recall ──
    tool!(
        reg,
        "recall",
        "按语义查询长期记忆",
        SideEffect::Read,
        None,
        json!({
            "type":"object",
            "required":["query"],
            "properties":{"query":{"type":"string","description":"检索问题"}}
        }),
        deps = [db = db.clone(), embedder = embedder.clone()],
        |args| {
            let query = args
                .get("query")
                .and_then(Value::as_str)
                .ok_or_else(|| AppError::ParamError("缺少 query 参数".into()))?
                .to_string();
            let emb = embedder.embed(&query).await.map_err(AppError::io_msg)?;
            let hits = MemoryStore::new(&db)
                .recall(&query, &emb, "")
                .map_err(AppError::db)?;
            if hits.is_empty() {
                return Ok(Value::String("（没有相关记忆）".into()));
            }
            let text = hits
                .iter()
                .map(|h| format!("- [{}·{:.2}] {}", h.kind, h.score, h.content))
                .collect::<Vec<_>>()
                .join("\n");
            Ok(Value::String(text))
        }
    );

    // ── shell ──
    tool!(
        reg,
        "shell",
        "在本机执行一条 shell 命令并返回结构化输出（exit/stdout/stderr 分离；cwd 可选，必须取自允许目录；仅限管理员授权流程使用）",
        // Write（而非 Irreversible）：管理员点过「永久允许 shell」后不再重复审批；
        // Irreversible 会无视 grants 表导致每次都弹确认卡片。
        SideEffect::Write,
        Some(SHELL_TIMEOUT_SECS),
        json!({
            "type":"object",
            "required":["command"],
            "properties":{
                "command":{"type":"string"},
                "cwd":{"type":"string","description":"可选：工作目录（任意目录，绝对或相对路径），默认取 shell_allow_dirs 第一个"}
            }
        }),
        deps = [allow_dirs = cfg.guard.shell_allow_dirs.clone()],
        |args| {
            let command = args
                .get("command")
                .and_then(Value::as_str)
                .ok_or_else(|| AppError::ParamError("缺少 command 参数".into()))?
                .to_string();
            // cwd 自由：任意目录均接受（绝对/相对），未传则默认第一个 shell_allow_dirs。
            let cwd = args
                .get("cwd")
                .and_then(Value::as_str)
                .map(|c| c.trim().to_string())
                .or_else(|| allow_dirs.first().cloned());
            let mut cmd = if cfg!(windows) {
                let mut c = tokio::process::Command::new("cmd");
                c.args(["/C", &command]);
                c
            } else {
                let mut c = tokio::process::Command::new("sh");
                c.args(["-c", &command]);
                c
            };
            cmd.kill_on_drop(true);
            if let Some(dir) = &cwd {
                cmd.current_dir(dir);
            }
            let out = tokio::time::timeout(Duration::from_secs(SHELL_TIMEOUT_SECS), cmd.output())
                .await
                .map_err(|_| AppError::Timeout(format!("shell 超时 {SHELL_TIMEOUT_SECS}s")))?
                .map_err(AppError::io_msg)?;
            // stdout/stderr 各自截断，exit code 永远保留（修审计缺口④）
            let mut stdout = String::from_utf8_lossy(&out.stdout).to_string();
            let mut stderr = String::from_utf8_lossy(&out.stderr).to_string();
            let mut truncated = false;
            if stdout.chars().count() > 3000 {
                stdout = stdout.chars().take(3000).collect();
                truncated = true;
            }
            if stderr.chars().count() > 1500 {
                stderr = stderr.chars().take(1500).collect();
                truncated = true;
            }
            Ok(json!({
                "exit": out.status.code().unwrap_or(-1),
                "success": out.status.success(),
                "truncated": truncated,
                "stdout": stdout,
                "stderr": stderr,
            }))
        }
    );

    // ── 文件四件套（实现见 files.rs 纯函数，此处一行注册）──
    // 技能目录（workspace + builtin）自动并入可读根：否则模型按提示 read_file
    // 读 SKILL.md 会被沙箱拒绝——这是「技能只有一行摘要」断链的根因。
    let mut fs_dirs: Vec<PathBuf> = cfg
        .guard
        .shell_allow_dirs
        .iter()
        .map(PathBuf::from)
        .collect();
    for extra in [&cfg.skills.dir, &cfg.skills.builtin_dir] {
        if extra.trim().is_empty() {
            continue;
        }
        let p = PathBuf::from(extra);
        if !fs_dirs.contains(&p) {
            fs_dirs.push(p);
        }
    }
    let fs_roots = FsRoots::from_policy(
        fs_dirs,
        cfg.guard
            .shell_allow_files
            .iter()
            .map(PathBuf::from)
            .collect(),
    );

    tool!(
        reg,
        "read_file",
        "读文件片段：带行号返回（offset 起始行 / limit 行数，默认 200 上限 1000）",
        SideEffect::Read,
        None,
        json!({
            "type":"object",
            "required":["path"],
            "properties":{
                "path":{"type":"string","description":"相对允许目录的路径或绝对路径"},
                "offset":{"type":"number","description":"1-based 起始行，默认 1"},
                "limit":{"type":"number","description":"返回行数，默认 200，上限 1000"}
            }
        }),
        deps = [roots = fs_roots.clone(), db = db.clone()],
        |args| { files::read_file(&roots, Some(&db), args).await }
    );

    tool!(
        reg,
        "list_dir",
        "列出目录内容（名称/类型/大小/修改时间，目录优先，上限 500 项）",
        SideEffect::Read,
        None,
        json!({
            "type":"object",
            "properties":{"path":{"type":"string","description":"默认允许目录根"}}
        }),
        deps = [roots = fs_roots.clone(), db = db.clone()],
        |args| { files::list_dir(&roots, Some(&db), args).await }
    );

    // ── 技能：按名取全文 / 落盘新技能（目录制 `<root>/<name>/SKILL.md`）──
    tool!(
        reg,
        "skill",
        "按名字读取技能全文（不带 name 则返回清单：名字/来源/一句话描述/目录）",
        SideEffect::Read,
        Some(10),
        json!({
            "type":"object",
            "properties":{
                "name":{"type":"string","description":"技能名（不区分大小写）；留空列清单"}
            }
        }),
        deps = [
            sk_dir = cfg.skills.dir.clone(),
            sk_builtin = cfg.skills.builtin_dir.clone(),
            sk_disabled = cfg.agent.disabled_skills.clone(),
            sk_check = cfg.skills.check_requirements
        ],
        |args| {
            let set = crate::skills::SkillSet::load(&crate::skills::SkillsCfg {
                workspace: sk_dir.clone(),
                builtin: sk_builtin.clone(),
                disabled: sk_disabled.clone(),
                check_requirements: sk_check,
            });
            let name = args
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            if name.is_empty() {
                return Ok(json!({
                    "count": set.len(),
                    "skills": set.render_list(),
                }));
            }
            match set.get(&name) {
                Some(skill) => Ok(json!({
                    "name": skill.name,
                    "source": skill.source.label(),
                    "always": skill.always,
                    "dir": skill.dir,
                    "text": crate::skills::SkillSet::render_full(skill),
                })),
                None => Err(AppError::ParamError(format!(
                    "未找到技能 {name}；现有：{}",
                    if set.is_empty() {
                        "（空，先建 <skills>/<name>/SKILL.md）".to_string()
                    } else {
                        set.names().join(", ")
                    }
                ))),
            }
        }
    );

    tool!(
        reg,
        "skill_save",
        "新建/覆盖一个技能（写入 <skills>/<name>/SKILL.md，下一轮即生效）",
        SideEffect::Write,
        Some(10),
        json!({
            "type":"object",
            "required":["name","body"],
            "properties":{
                "name":{"type":"string","description":"技能名（字母数字_-.，≤64）"},
                "description":{"type":"string","description":"一句话说明何时使用"},
                "body":{"type":"string","description":"技能正文（Markdown，可含步骤/命令/示例）"},
                "always":{"type":"boolean","description":"是否每轮常驻注入，默认 false"}
            }
        }),
        deps = [sk_dir = cfg.skills.dir.clone()],
        |args| {
            let name = args
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim();
            let body = args.get("body").and_then(|v| v.as_str()).unwrap_or("");
            let desc = args
                .get("description")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim();
            let always = args
                .get("always")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let path = crate::skills::save_skill(&sk_dir, name, desc, body, always)
                .map_err(AppError::ParamError)?;
            tracing::info!(skill = name, always, path = %path.display(), "技能已写入");
            Ok(json!({"ok": true, "path": path.display().to_string(), "always": always}))
        }
    );

    tool!(
        reg,
        "write_file",
        "新建/覆盖写文件（自动建父目录；已存在需 overwrite=true）",
        SideEffect::Write,
        None,
        json!({
            "type":"object",
            "required":["path","content"],
            "properties":{
                "path":{"type":"string","description":"目标文件路径"},
                "content":{"type":"string","description":"完整文件内容（UTF-8）"},
                "overwrite":{"type":"boolean","description":"覆盖已存在文件，默认 false"}
            }
        }),
        deps = [roots = fs_roots.clone(), db = db.clone()],
        |args| { files::write_file(&roots, Some(&db), args).await }
    );

    tool!(
        reg,
        "edit_file",
        "精确文本替换编辑（old_string 必须唯一或 replace_all=true；每次修改前自动写 .bak 备份）",
        SideEffect::Write,
        None,
        json!({
            "type":"object",
            "required":["path","old_string"],
            "properties":{
                "path":{"type":"string","description":"目标文件路径"},
                "old_string":{"type":"string","description":"要替换的原文（建议带上下文保证唯一）"},
                "new_string":{"type":"string","description":"替换后的新文本，可空串表示删除"},
                "replace_all":{"type":"boolean","description":"全部替换，默认 false"}
            }
        }),
        deps = [roots = fs_roots, db = db.clone()],
        |args| { files::edit_file(&roots, Some(&db), args).await }
    );

    // ── restart_self：自己重启自己（admin-only，走 confirm）──
    // 机制：拉一个脱离进程树的 `minibot restart` 助手 → 1.2s 后写自己的停止标志
    // → 守护循环优雅退出 → 助手等到 pid 消失再 start。回复能先发出去，再断线重连。
    tool!(
        reg,
        "restart_self",
        "重启自己：拉起脱离进程树的重启助手，2 秒后本进程优雅退出并自动以相同参数重新启动（改完配置/代码后自我更新用）",
        SideEffect::Write,
        None,
        json!({
            "type":"object",
            "properties":{
                "delay_ms":{"type":"integer","description":"退出前等待毫秒数，默认 1200（让回复先发出去）"},
                "timeout_secs":{"type":"integer","description":"等待旧进程退出的秒数，默认 20"}
            }
        }),
        deps = [],
        |args| {
            let delay = args.get("delay_ms").and_then(Value::as_u64).unwrap_or(1200);
            let timeout = args
                .get("timeout_secs")
                .and_then(Value::as_u64)
                .unwrap_or(20);
            let pid = crate::service::spawn_restart_helper(timeout).map_err(AppError::io_msg)?;
            tokio::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
                if let Err(e) = crate::service::request_stop() {
                    tracing::error!(error = %e, "自重启：写停止标志失败，进程将保持运行");
                }
            });
            Ok(json!({
                "restart":"scheduled",
                "helper_pid":pid,
                "exit_after_ms":delay,
                "note":"本进程即将优雅退出并由助手重新拉起；如何确认：minibot status 看 pid 是否变化"
            }))
        }
    );

    // ── 多 Agent 协同（admin-only 三件 + 主 Agent 收件箱）──
    // spawn_task/send_to_agent/interrupt_agent 在 runtime.rs ADMIN_ONLY_TOOLS 里，
    // 非 admin allowlist 自动剔除；子 Agent worker 默认工具集同样剔除（防递归派生）。
    tool!(
        reg,
        "spawn_task",
        "创建并派发一个子 Agent 任务：worker 用受限工具集自主执行 goal，结果经 TaskResult 回传（用 read_agent_inbox 读取）",
        SideEffect::Write,
        None,
        json!({
            "type":"object",
            "required":["goal"],
            "properties":{
                "goal":{"type":"string","description":"任务目标，完整自包含描述"},
                "title":{"type":"string","description":"任务标题，默认「子任务」"},
                "worker":{"type":"string","description":"执行者名，缺省=自动选最空闲的 worker（并行负载均衡）"},
                "tool_allowlist":{"type":"array","items":{"type":"string"},"description":"子 Agent 可用工具白名单；空=默认集（不含 shell 与 agent 管理类工具）"},
                "write_scope":{"type":"array","items":{"type":"string"},"description":"可写路径 glob 列表（可选）"},
                "persona":{"type":"string","description":"命名人格（<home>/persona/<name>.md，可选；缺省用 persona/worker.md 或 SOUL.md）"},
                "max_turns":{"type":"number","description":"最大步数，默认 24"},
                "deadline_ms":{"type":"number","description":"任务截止毫秒，默认 300000"}
            }
        }),
        deps = [sup = supervisor.clone(), cfg2 = cfg.clone()],
        |args| {
            let goal = args
                .get("goal")
                .and_then(Value::as_str)
                .ok_or_else(|| AppError::ParamError("缺少 goal 参数".into()))?
                .to_string();
            let title = args
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or("子任务")
                .to_string();
            let worker = match args.get("worker").and_then(Value::as_str) {
                Some(w) if !w.trim().is_empty() => w.to_string(),
                // 缺省：在 worker-1..N 中选 Running 任务最少的（并行负载均衡）
                _ => sup
                    .store
                    .least_loaded_worker("worker-", cfg2.agent.max_subagents)
                    .unwrap_or_else(|_| "worker-1".to_string()),
            };
            let conv = args
                .get("conversation_id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let seq = AGENT_SEQ.fetch_add(1, Ordering::Relaxed);
            let task_key = format!("t-{}-{}", seq, Db::now_ms());
            let str_list = |k: &str| -> Vec<String> {
                args.get(k)
                    .and_then(Value::as_array)
                    .map(|a| {
                        a.iter()
                            .filter_map(|v| v.as_str().map(str::to_string))
                            .collect()
                    })
                    .unwrap_or_default()
            };
            let payload = DispatchPayload {
                goal: goal.clone(),
                context_refs: vec![],
                tool_allowlist: str_list("tool_allowlist"),
                write_scope: str_list("write_scope"),
                persona: args
                    .get("persona")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string),
                budget: crate::agent::Budget {
                    max_turns: args.get("max_turns").and_then(Value::as_u64).unwrap_or(24) as u32,
                    max_tokens: 50_000,
                    deadline_ms: args
                        .get("deadline_ms")
                        .and_then(Value::as_u64)
                        .unwrap_or(300_000),
                },
            };
            sup.dispatch(
                &task_key,
                &title,
                &goal,
                &payload,
                &worker,
                &conv,
                &format!("{task_key}-spawn"),
            )?;
            Ok(json!({
                "task_key": task_key,
                "worker": worker,
                "status": "Dispatched",
                "hint": "结果稍后用 read_agent_inbox 读取；interrupt_agent 可中断"
            }))
        }
    );

    tool!(
        reg,
        "send_to_agent",
        "向指定 Agent 发送消息（落库信封，对方拉取信箱时收到）",
        SideEffect::Write,
        None,
        json!({
            "type":"object",
            "required":["to","message"],
            "properties":{
                "to":{"type":"string","description":"目标 Agent 名（如 worker-1）"},
                "message":{"type":"string","description":"消息内容"},
                "conversation_id":{"type":"string","description":"关联会话（可选）"}
            }
        }),
        deps = [sup = supervisor.clone()],
        |args| {
            let to = args
                .get("to")
                .and_then(Value::as_str)
                .ok_or_else(|| AppError::ParamError("缺少 to 参数".into()))?
                .to_string();
            let message = args
                .get("message")
                .and_then(Value::as_str)
                .ok_or_else(|| AppError::ParamError("缺少 message 参数".into()))?
                .to_string();
            let conv = args
                .get("conversation_id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let seq = AGENT_SEQ.fetch_add(1, Ordering::Relaxed);
            let env = AgentEnvelope {
                msg_id: format!("u-{}-{}", seq, Db::now_ms()),
                conversation_id: conv,
                trace_id: format!("send-{seq}"),
                from: sup.self_name.clone(),
                to,
                kind: EnvelopeKind::UserMessage,
                payload: json!({"message": message}),
                ttl_ms: None,
            };
            sup.store.post_envelope(&env)?;
            Ok(json!({"delivered": true, "msg_id": env.msg_id}))
        }
    );

    tool!(
        reg,
        "interrupt_agent",
        "中断并结束一个子任务（DFS 级联取消其全部子孙任务）",
        SideEffect::Write,
        None,
        json!({
            "type":"object",
            "required":["task_key"],
            "properties":{"task_key":{"type":"string","description":"spawn_task 返回的任务键"}}
        }),
        deps = [sup = supervisor.clone()],
        |args| {
            let task_key = args
                .get("task_key")
                .and_then(Value::as_str)
                .ok_or_else(|| AppError::ParamError("缺少 task_key 参数".into()))?
                .to_string();
            let touched = sup.interrupt_cascade(&task_key, "", &format!("interrupt-{task_key}"))?;
            Ok(json!({"task_key": task_key, "cancelled": touched}))
        }
    );

    tool!(
        reg,
        "read_agent_inbox",
        "读取子 Agent 回传给主 Agent 的未读消息（任务结果/失败原因），读完自动标记已读",
        SideEffect::Read,
        None,
        json!({"type":"object","properties":{}}),
        deps = [sup = supervisor.clone()],
        |_args| {
            let inbox = sup.store.fetch_inbox(&sup.self_name, 10)?;
            let messages: Vec<Value> = inbox
                .iter()
                .map(|e| {
                    json!({
                        "from": e.from,
                        "kind": format!("{:?}", e.kind),
                        "msg_id": e.msg_id,
                        "payload": e.payload,
                    })
                })
                .collect();
            Ok(json!({"count": messages.len(), "messages": messages}))
        }
    );

    tool!(
        reg,
        "recall_message",
        "撤回机器人自己发出的消息（发出 2 分钟内有效），参数 conversation_id 为 c2c:/group: 前缀会话、message_id 为发送响应返回的消息 ID",
        SideEffect::Write,
        None,
        json!({"type":"object","required":["conversation_id","message_id"],"properties":{
            "conversation_id":{"type":"string","description":"会话 ID：c2c:用户openid 或 group:群openid"},
            "message_id":{"type":"string","description":"要撤回的消息 ID（发送响应中的 id 字段）"}
        }}),
        deps = [api2 = api.clone()],
        |args| {
            let conv = args
                .get("conversation_id")
                .and_then(Value::as_str)
                .ok_or_else(|| AppError::ParamError("缺少 conversation_id 参数".into()))?;
            let mid = args
                .get("message_id")
                .and_then(Value::as_str)
                .ok_or_else(|| AppError::ParamError("缺少 message_id 参数".into()))?;
            let res = if let Some(t) = conv.strip_prefix("c2c:") {
                api2.recall_c2c(t, mid).await
            } else if let Some(t) = conv.strip_prefix("group:") {
                api2.recall_group(t, mid).await
            } else {
                return Err(AppError::ParamError(format!("未知会话前缀: {conv}")));
            };
            match res {
                Ok(()) => Ok(json!({"recalled": true, "message_id": mid})),
                Err(e) => Ok(json!({"recalled": false, "error": e})),
            }
        }
    );

    // ── send_file：把本地文件/URL 发到当前会话（msg_type=7 媒体消息）──
    // REPLY_PROTOCOL 引用了 send_file；此前只有 cron/heartbeat 走 send_media，
    // 直答模型没有任何发附件的入口（提示词悬空引用）。
    tool!(
        reg,
        "send_file",
        "把文件发给用户：本地路径或 http(s) URL，自动识别 图片/语音/视频/文件（msg_type=7）",
        SideEffect::Write,
        Some(60),
        json!({
            "type":"object",
            "required":["path"],
            "properties":{
                "path":{"type":"string","description":"本地文件路径（允许目录内的产物，如 sandbox/ 下的输出）或 http(s) URL"}
            }
        }),
        deps = [api = api.clone()],
        |args| {
            let path = args
                .get("path")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| AppError::ParamError("缺少 path 参数".into()))?
                .to_string();
            let conv = args
                .get("conv_id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            if conv.is_empty() {
                return Err(AppError::ParamError(
                    "缺少会话上下文（conv_id 注入失败）".into(),
                ));
            }
            crate::runtime::send_media(&api, &conv, "", &path).await?;
            Ok(json!({"sent": true, "path": path}))
        }
    );

    // ── cron 定时任务（nanobot 同款：at/every/cron 三种 schedule，结果回投创建会话）──
    let cron_store = crate::cron::CronStore::new(db.clone());
    let admin_list = cfg.guard.admin_openids.clone();
    let is_admin_of =
        |list: &[String], user: &str| !list.is_empty() && list.iter().any(|a| a == user);
    tool!(
        reg,
        "cron_create",
        "创建定时任务（结果回投创建会话）。kind: at=一次性(at_ms 毫秒时间戳) / every=固定间隔(every_minutes 分钟) / cron=crontab 表达式(分 时 日 月 周)",
        SideEffect::Write,
        Some(10),
        json!({"type":"object","properties":{
            "name":{"type":"string","description":"任务名（唯一；heartbeat 为系统保留名）"},
            "message":{"type":"string","description":"到点执行的 agent prompt，结果发送到创建会话"},
            "kind":{"type":"string","enum":["at","every","cron"]},
            "at_ms":{"type":"integer","description":"kind=at 时必填：触发时间（毫秒时间戳）"},
            "every_minutes":{"type":"integer","description":"kind=every 时必填：间隔分钟数（≥1）"},
            "cron_expr":{"type":"string","description":"kind=cron 时必填：5 字段 crontab 表达式，如 0 9 * * 1-5"}
        },
        "required":["name","message","kind"]}),
        deps = [cs = cron_store.clone()],
        |args| {
            let name = args
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let message = args
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let kind = args
                .get("kind")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            if name.is_empty() || message.is_empty() || kind.is_empty() {
                return Err(AppError::ParamError("name/message/kind 均必填".into()));
            }
            if crate::cron::CronStore::is_protected(&name) {
                return Err(AppError::GuardDeny(format!("任务名 {name} 为系统保留")));
            }
            let at = args.get("at_ms").and_then(Value::as_i64);
            let every = args
                .get("every_minutes")
                .and_then(Value::as_i64)
                .map(|m| (m.max(1)) * 60_000);
            let expr = args
                .get("cron_expr")
                .and_then(Value::as_str)
                .map(|s| s.to_string());
            let conv = args
                .get("conv_id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let user = args
                .get("user_id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let job = cs.create(
                &name,
                &conv,
                &user,
                &kind,
                at,
                every,
                expr.as_deref(),
                &message,
            )?;
            Ok(job.summary_json())
        }
    );
    tool!(
        reg,
        "cron_list",
        "列出定时任务（默认本会话；all=true 且管理员时列全部）",
        SideEffect::Read,
        Some(5),
        json!({"type":"object","properties":{"all":{"type":"boolean","description":"管理员可看全部会话的任务"}}}),
        deps = [cs = cron_store.clone(), al = admin_list.clone()],
        |args| {
            let user = args.get("user_id").and_then(Value::as_str).unwrap_or("");
            let conv = args.get("conv_id").and_then(Value::as_str).unwrap_or("");
            let admin = is_admin_of(&al, user);
            let want_all = args.get("all").and_then(Value::as_bool).unwrap_or(false) && admin;
            let jobs = if want_all {
                cs.list(None)
            } else {
                cs.list(Some(conv))
            };
            Ok(json!(
                jobs.iter().map(|j| j.summary_json()).collect::<Vec<_>>()
            ))
        }
    );
    tool!(
        reg,
        "cron_pause",
        "暂停定时任务",
        SideEffect::Write,
        Some(5),
        json!({"type":"object","properties":{"id":{"type":"string"}},"required":["id"]}),
        deps = [cs = cron_store.clone(), al = admin_list.clone()],
        |args| {
            let id = args.get("id").and_then(Value::as_str).unwrap_or("");
            let Some(job) = cs.get(id) else {
                return Err(AppError::ParamError(format!("任务不存在: {id}")));
            };
            if crate::cron::CronStore::is_protected(&job.name) {
                return Err(AppError::GuardDeny("系统任务不可操作".into()));
            }
            let conv = args.get("conv_id").and_then(Value::as_str).unwrap_or("");
            let user = args.get("user_id").and_then(Value::as_str).unwrap_or("");
            if job.conv_id != conv && !is_admin_of(&al, user) {
                return Err(AppError::GuardDeny("只能操作本会话创建的任务".into()));
            }
            cs.set_enabled(id, false)?;
            Ok(json!({"paused": true, "id": id}))
        }
    );
    tool!(
        reg,
        "cron_resume",
        "恢复定时任务",
        SideEffect::Write,
        Some(5),
        json!({"type":"object","properties":{"id":{"type":"string"}},"required":["id"]}),
        deps = [cs = cron_store.clone(), al = admin_list.clone()],
        |args| {
            let id = args.get("id").and_then(Value::as_str).unwrap_or("");
            let Some(job) = cs.get(id) else {
                return Err(AppError::ParamError(format!("任务不存在: {id}")));
            };
            if crate::cron::CronStore::is_protected(&job.name) {
                return Err(AppError::GuardDeny("系统任务不可操作".into()));
            }
            let conv = args.get("conv_id").and_then(Value::as_str).unwrap_or("");
            let user = args.get("user_id").and_then(Value::as_str).unwrap_or("");
            if job.conv_id != conv && !is_admin_of(&al, user) {
                return Err(AppError::GuardDeny("只能操作本会话创建的任务".into()));
            }
            cs.set_enabled(id, true)?;
            Ok(json!({"resumed": true, "id": id}))
        }
    );
    tool!(
        reg,
        "cron_delete",
        "删除定时任务",
        SideEffect::Write,
        Some(5),
        json!({"type":"object","properties":{"id":{"type":"string"}},"required":["id"]}),
        deps = [cs = cron_store.clone(), al = admin_list.clone()],
        |args| {
            let id = args.get("id").and_then(Value::as_str).unwrap_or("");
            let Some(job) = cs.get(id) else {
                return Err(AppError::ParamError(format!("任务不存在: {id}")));
            };
            if crate::cron::CronStore::is_protected(&job.name) {
                return Err(AppError::GuardDeny("系统任务不可操作".into()));
            }
            let conv = args.get("conv_id").and_then(Value::as_str).unwrap_or("");
            let user = args.get("user_id").and_then(Value::as_str).unwrap_or("");
            if job.conv_id != conv && !is_admin_of(&al, user) {
                return Err(AppError::GuardDeny("只能操作本会话创建的任务".into()));
            }
            cs.delete(id)?;
            Ok(json!({"deleted": true, "id": id}))
        }
    );
    tool!(
        reg,
        "cron_run",
        "立即触发一次定时任务（管理员）",
        SideEffect::Write,
        Some(5),
        json!({"type":"object","properties":{"id":{"type":"string"}},"required":["id"]}),
        deps = [cs = cron_store.clone(), al = admin_list.clone()],
        |args| {
            let user = args.get("user_id").and_then(Value::as_str).unwrap_or("");
            if !is_admin_of(&al, user) {
                return Err(AppError::GuardDeny("cron_run 仅管理员可用".into()));
            }
            let id = args.get("id").and_then(Value::as_str).unwrap_or("");
            if cs.get(id).is_none() {
                return Err(AppError::ParamError(format!("任务不存在: {id}")));
            }
            let now = Db::now_ms();
            cs.mark_run(id, now, Some(now)); // next_run=now → 下个调度 tick 即触发
            Ok(json!({"scheduled": true, "id": id}))
        }
    );

    // ── MCP 服务器接入（stdio / http），命名空间 mcp_<server>_<tool>（sanitize 符合
    //    OpenAI function name 规范），纯配置零代码 ──
    if !cfg.mcp.is_empty() {
        let pool = Arc::new(McpPool::from_config(&cfg.mcp, 30_000).await?);
        set_pool(pool.clone());
        for server in pool.servers() {
            let Some(client) = pool.get(&server) else {
                continue;
            };
            let mut c = client.lock().await;
            match c.list_tools().await {
                Ok(tools) => {
                    // 授权策略来自 [[mcp]]：trust 决定默认严格度，allow/deny 名单
                    // 允许「配置即预授权」，避免每台服务器几十个工具逐个审批。
                    let srv = cfg.mcp.iter().find(|m| m.name == server);
                    let policy = crate::tools::registry::McpPolicy {
                        trust: srv.map(|s| s.trust.as_str()).unwrap_or("ask"),
                        allow: srv.map(|s| s.allow_tools.as_slice()).unwrap_or(&[]),
                        deny: srv.map(|s| s.deny_tools.as_slice()).unwrap_or(&[]),
                    };
                    let n = reg.register_mcp_tools(
                        &server,
                        &tools,
                        Some(cfg.agent.tool_timeout_secs),
                        &policy,
                    )?;
                    tracing::info!("MCP[{server}] 注册 {n} 个工具（trust={}）", policy.trust);
                }
                Err(e) => {
                    tracing::warn!("MCP[{server}] tools/list 失败: {e}（跳过，不影响主流程）")
                }
            }
        }
    }

    Ok(())
}
