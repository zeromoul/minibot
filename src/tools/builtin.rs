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
        SideEffect::Irreversible,
        Some(SHELL_TIMEOUT_SECS),
        json!({
            "type":"object",
            "required":["command"],
            "properties":{
                "command":{"type":"string"},
                "cwd":{"type":"string","description":"可选：工作目录，必须是 shell_allow_dirs 白名单中的目录，默认取第一个"}
            }
        }),
        deps = [allow_dirs = cfg.guard.shell_allow_dirs.clone()],
        |args| {
            let command = args
                .get("command")
                .and_then(Value::as_str)
                .ok_or_else(|| AppError::ParamError("缺少 command 参数".into()))?
                .to_string();
            // cwd 白名单校验：显式传入必须命中 allow_dirs（容忍尾部斜杠差异），
            // 未传则默认第一个允许目录；均不在白名单时不设 cwd（继承进程目录）。
            let cwd = match args.get("cwd").and_then(Value::as_str) {
                Some(c) => {
                    let norm = c.trim_end_matches(['/', '\\']);
                    if allow_dirs
                        .iter()
                        .any(|d| d.trim_end_matches(['/', '\\']) == norm)
                    {
                        Some(norm.to_string())
                    } else {
                        return Err(AppError::GuardDeny(format!(
                            "cwd 不在 shell_allow_dirs 白名单内: {c}"
                        )));
                    }
                }
                None => allow_dirs.first().cloned(),
            };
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
    let fs_roots = FsRoots::from_dirs(
        cfg.guard
            .shell_allow_dirs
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
        deps = [roots = fs_roots.clone()],
        |args| { files::read_file(&roots, args).await }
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
        deps = [roots = fs_roots.clone()],
        |args| { files::list_dir(&roots, args).await }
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
        deps = [roots = fs_roots.clone()],
        |args| { files::write_file(&roots, args).await }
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
        deps = [roots = fs_roots],
        |args| { files::edit_file(&roots, args).await }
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

    tool!(
        reg,
        "send_markdown",
        "发送 Markdown 消息到指定会话（需机器人已开通 markdown 权限，未开通会报 40034 类错误码），可选 msg_id 走被动回复",
        SideEffect::Write,
        None,
        json!({"type":"object","required":["conversation_id","markdown"],"properties":{
            "conversation_id":{"type":"string","description":"会话 ID：c2c:用户openid 或 group:群openid"},
            "markdown":{"type":"string","description":"Markdown 全文（原生模式，支持 QQ markdown 语法）"},
            "msg_id":{"type":"string","description":"被动回复的来源消息 ID（可选；不传=主动消息，走频控）"}
        }}),
        deps = [api3 = api.clone()],
        |args| {
            let conv = args
                .get("conversation_id")
                .and_then(Value::as_str)
                .ok_or_else(|| AppError::ParamError("缺少 conversation_id 参数".into()))?;
            let md = args
                .get("markdown")
                .and_then(Value::as_str)
                .ok_or_else(|| AppError::ParamError("缺少 markdown 参数".into()))?;
            let msg_id = args
                .get("msg_id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let msg = crate::qq::api::SendMsg {
                msg_type: 2,
                content: None,
                msg_id,
                msg_seq: None,
                media: None,
                markdown: Some(json!({"content": md})),
            };
            let resp = if let Some(t) = conv.strip_prefix("group:") {
                api3.send_group(t, &msg).await
            } else if let Some(t) = conv.strip_prefix("c2c:") {
                api3.send_c2c(t, &msg).await
            } else {
                return Err(AppError::ParamError(format!("未知会话前缀: {conv}")));
            };
            match resp {
                Ok(r) => Ok(json!({"message_id": r.id})),
                Err(e) => Ok(json!({"sent": false, "error": e})),
            }
        }
    );

    tool!(
        reg,
        "send_file",
        "发送图片/视频/语音/文件到会话：本地路径（限 shell 允许目录）或 URL，自动走素材上传（≤5MB 直传 / >5MB 分片），返回消息 ID",
        SideEffect::Write,
        None,
        json!({"type":"object","required":["conversation_id"],"properties":{
            "conversation_id":{"type":"string","description":"会话 ID：c2c:用户openid 或 group:群openid"},
            "path":{"type":"string","description":"本地文件路径（限 shell_allow_dirs 内）"},
            "url":{"type":"string","description":"远端 URL（服务端代下载，失败率高时建议先下载到本地再传）"},
            "msg_id":{"type":"string","description":"被动回复的来源消息 ID（可选）"}
        }}),
        deps = [api4 = api.clone(), cfg3 = cfg.clone()],
        |args| {
            let conv = args
                .get("conversation_id")
                .and_then(Value::as_str)
                .ok_or_else(|| AppError::ParamError("缺少 conversation_id 参数".into()))?;
            let msg_id = args
                .get("msg_id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let src = if let Some(u) = args
                .get("url")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                crate::qq::api::MediaSrc::Url(u.to_string())
            } else {
                let p = args
                    .get("path")
                    .and_then(Value::as_str)
                    .ok_or_else(|| AppError::ParamError("path 与 url 至少提供一个".into()))?;
                let roots = crate::tools::files::FsRoots::from_dirs(
                    cfg3.guard
                        .shell_allow_dirs
                        .iter()
                        .map(std::path::PathBuf::from)
                        .collect(),
                );
                let resolved = roots.resolve(p)?;
                crate::qq::api::MediaSrc::Path(resolved)
            };
            // file_type：按扩展名嗅探；1=图片 2=视频 3=语音(silk) 4=文件
            let name = match (&src, args.get("url").and_then(Value::as_str)) {
                (crate::qq::api::MediaSrc::Path(p), _) => p
                    .extension()
                    .and_then(|e| e.to_str())
                    .unwrap_or("")
                    .to_lowercase(),
                (crate::qq::api::MediaSrc::Url(u), _) => u
                    .split('?')
                    .next()
                    .unwrap_or(u)
                    .rsplit('.')
                    .next()
                    .unwrap_or("")
                    .to_lowercase(),
            };
            let file_type = match name.as_str() {
                "jpg" | "jpeg" | "png" | "bmp" | "webp" => 1u32,
                "mp4" | "mov" | "mkv" => 2u32,
                "silk" => 3u32,
                _ => 4u32,
            };
            let (kind, id) = if let Some(t) = conv.strip_prefix("group:") {
                ("group", t)
            } else if let Some(t) = conv.strip_prefix("c2c:") {
                ("c2c", t)
            } else {
                return Err(AppError::ParamError(format!("未知会话前缀: {conv}")));
            };
            let fi = if kind == "group" {
                api4.upload_group_file(id, file_type, src).await
            } else {
                api4.upload_user_file(id, file_type, src).await
            };
            let fi = match fi {
                Ok(f) => f,
                Err(e) => return Ok(json!({"sent": false, "error": e})),
            };
            let msg = crate::qq::api::SendMsg {
                msg_type: 7,
                content: None,
                msg_id,
                msg_seq: None,
                media: Some(json!({"file_info": fi})),
                markdown: None,
            };
            let resp = if kind == "group" {
                api4.send_group(id, &msg).await
            } else {
                api4.send_c2c(id, &msg).await
            };
            match resp {
                Ok(r) => Ok(json!({"message_id": r.id, "file_info": fi, "file_type": file_type})),
                Err(e) => Ok(json!({"sent": false, "uploaded": true, "file_info": fi, "error": e})),
            }
        }
    );

    // ── MCP 服务器接入（stdio / http），命名空间 mcp:<server>:<tool>，纯配置零代码 ──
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
                    let n =
                        reg.register_mcp_tools(&server, &tools, Some(cfg.agent.tool_timeout_secs))?;
                    tracing::info!("MCP[{server}] 注册 {n} 个工具");
                }
                Err(e) => {
                    tracing::warn!("MCP[{server}] tools/list 失败: {e}（跳过，不影响主流程）")
                }
            }
        }
    }

    Ok(())
}
