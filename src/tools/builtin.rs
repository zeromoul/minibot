//! 内置工具注册中心：所有 builtin 工具集中在此文件注册。
//!
//! 添加一个新工具 = 只改本文件一处（`tool!` 一行宏 + 闭包体），无需再动 runtime.rs：
//! - 简单工具：直接在 `register_all` 里用 `tool!` 宏（闭包体 + schema + 副作用级别一次声明）；
//! - 复杂工具（如文件工具）：实现在自己的模块（`files.rs`），在本文件加一行注册。
//!
//! MCP 工具不走本文件：`[[mcp]]` 配置块由 `register_all` 末尾统一接入，纯配置零代码。

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};

use crate::config::Config;
use crate::context::embedder::Embedder;
use crate::context::store::MemoryStore;
use crate::error::{AppError, AppResult};
use crate::guard::{Guard, Verdict};
use crate::store::db::Db;
use crate::tools::files::{self, FsRoots};
use crate::tools::mcp_pool::{McpPool, set_pool};
use crate::tools::registry::{Registry, SideEffect, Tool, ToolDef};

pub const FETCH_MAX_CHARS: usize = 20_000;
pub const SHELL_TIMEOUT_SECS: u64 = 30;
pub const SHELL_OUT_MAX_CHARS: usize = 4_000;

fn io_err<E: std::fmt::Display>(e: E) -> AppError {
    AppError::Io(std::io::Error::other(e.to_string()))
}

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
}

/// 注册全部 builtin 工具 + 接入 MCP 配置。新增工具只改本函数。
pub async fn register_all(reg: &mut Registry, d: &BuiltinDeps) -> AppResult<()> {
    let db = d.db.clone();
    let embedder = d.embedder.clone();
    let cfg = d.cfg.clone();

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
                .map_err(io_err)?;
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
            let emb = embedder.embed(&content).await.map_err(io_err).ok();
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
            let emb = embedder.embed(&query).await.map_err(io_err)?;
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
        "在本机执行一条 shell 命令并返回输出（仅限管理员授权流程使用）",
        SideEffect::Irreversible,
        Some(SHELL_TIMEOUT_SECS),
        json!({
            "type":"object",
            "required":["command"],
            "properties":{"command":{"type":"string"}}
        }),
        deps = [cwd = cfg.guard.shell_allow_dirs.first().cloned()],
        |args| {
            let command = args
                .get("command")
                .and_then(Value::as_str)
                .ok_or_else(|| AppError::ParamError("缺少 command 参数".into()))?
                .to_string();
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
                .map_err(io_err)?;
            let text = format!(
                "exit={} stdout={} stderr={}",
                out.status.code().unwrap_or(-1),
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr),
            )
            .chars()
            .take(SHELL_OUT_MAX_CHARS)
            .collect::<String>();
            Ok(Value::String(text))
        }
    );

    // ── 文件四件套（复杂工具，实现见 files.rs，此处一行注册）──
    let fs_roots = FsRoots::from_dirs(
        cfg.guard
            .shell_allow_dirs
            .iter()
            .map(PathBuf::from)
            .collect(),
    );
    reg.register(
        ToolDef {
            name: "read_file".into(),
            description: "读文件片段：带行号返回（offset 起始行 / limit 行数，默认 200 上限 1000）"
                .into(),
            input_schema: json!({
                "type":"object",
                "required":["path"],
                "properties":{
                    "path":{"type":"string","description":"相对允许目录的路径或绝对路径"},
                    "offset":{"type":"number","description":"1-based 起始行，默认 1"},
                    "limit":{"type":"number","description":"返回行数，默认 200，上限 1000"}
                }
            }),
            side_effect: SideEffect::Read,
            timeout_secs: None,
        },
        Box::new(files::ReadFileTool {
            roots: fs_roots.clone(),
        }),
    )?;
    reg.register(
        ToolDef {
            name: "list_dir".into(),
            description: "列出目录内容（名称/类型/大小/修改时间，目录优先，上限 500 项）".into(),
            input_schema: json!({
                "type":"object",
                "properties":{"path":{"type":"string","description":"默认允许目录根"}}
            }),
            side_effect: SideEffect::Read,
            timeout_secs: None,
        },
        Box::new(files::ListDirTool {
            roots: fs_roots.clone(),
        }),
    )?;
    reg.register(
        ToolDef {
            name: "write_file".into(),
            description: "新建/覆盖写文件（自动建父目录；已存在需 overwrite=true）".into(),
            input_schema: json!({
                "type":"object",
                "required":["path","content"],
                "properties":{
                    "path":{"type":"string","description":"目标文件路径"},
                    "content":{"type":"string","description":"完整文件内容（UTF-8）"},
                    "overwrite":{"type":"boolean","description":"覆盖已存在文件，默认 false"}
                }
            }),
            side_effect: SideEffect::Write,
            timeout_secs: None,
        },
        Box::new(files::WriteFileTool {
            roots: fs_roots.clone(),
        }),
    )?;
    reg.register(
        ToolDef {
            name: "edit_file".into(),
            description: "精确文本替换编辑（old_string 必须唯一或 replace_all=true；每次修改前自动写 .bak 备份）".into(),
            input_schema: json!({
                "type":"object",
                "required":["path","old_string"],
                "properties":{
                    "path":{"type":"string","description":"目标文件路径"},
                    "old_string":{"type":"string","description":"要替换的原文（建议带上下文保证唯一）"},
                    "new_string":{"type":"string","description":"替换后的新文本，可空串表示删除"},
                    "replace_all":{"type":"boolean","description":"全部替换，默认 false"}
                }
            }),
            side_effect: SideEffect::Write,
            timeout_secs: None,
        },
        Box::new(files::EditFileTool { roots: fs_roots }),
    )?;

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
