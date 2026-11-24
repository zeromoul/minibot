//! 运行时装配（task-1 架构定案的最小实现版）：
//! QQ 网关事件 → 去重 → 防护三道闸 → 短期记忆落库/压缩 → 长期记忆检索 →
//! LLM 直答 / Planner（Plan-and-Execute + ReAct）→ 内置工具 + MCP 工具 → 分段回复。
//!
//! 并发模型：main 侧 `Semaphore(8)` 限并发 per-event task；Db 单写者由
//! `Db::lock()`（std Mutex + WAL busy_timeout 5s）保证；周期任务（孤儿回收 /
//! 遗忘扫描）走 `maintenance_loop`。

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use tracing::{error, info, warn};

use crate::agent::{
    AgentEnvelope, DispatchPayload, EnvelopeKind, Supervisor, TaskResult, TaskStatus,
};
use crate::config::Config;
use crate::confirm::{ConfirmGrants, PendingConfirms};
use crate::context::budget::estimate_tokens;
use crate::context::compress::Compression;
use crate::context::embedder::Embedder;
use crate::context::store::MemoryStore;
use crate::error::{AppError, AppResult};
use crate::guard::Verdict;
use crate::hotcfg::HotCfg;
use crate::llm::client::{LlmClient, RouteKind};
use crate::planner::{LlmBridge, Planner, TerminationReason, ToolCtx, ToolExecutor};
use crate::qq::api::{MediaSrc, QqApi, SendMsg};
use crate::qq::gateway::QqEvent;
use crate::store::db::Db;
use crate::tools;
use crate::tools::registry::{Registry, SideEffect};
use rusqlite::params;

const WINDOW_TOKEN_BUDGET: usize = 4000;

/// `grant session <工具|前缀>` 的默认有效期：1 小时（过期自动失效，无需 revoke）。
const SESSION_GRANT_TTL_MS: i64 = 60 * 60 * 1000;
/// 直答工具预算耗尽时的收尾提示（nanobot `BUDGET_EXHAUSTED_FINALIZATION_PROMPT` 同款）。
/// 关键：这次请求不带工具（tools=[]），物理上不允许模型再"请求工具"，只能基于已有证据作答。
const BUDGET_EXHAUSTED_FINALIZE_PROMPT: &str = "本轮工具调用预算已用尽。仅根据以上对话与工具结果，\
给出简洁的最终答复；不要调用或请求工具；除非上面的证据明确显示任务已完成，否则不要声称已完成；\
说明已经做了什么、还剩什么、下一步建议。";

// ─────────────────────────────────────────────────────────────────────────────
// planner 适配层：ToolExecutor / LlmBridge
// ─────────────────────────────────────────────────────────────────────────────

/// 确认钩子闭包：注册待确认项并触发 QQ 提示，返回 false 让 dispatch 走拒绝路径。
type ConfirmClosure = Box<dyn Fn(&str, &str) -> AppResult<bool> + Send + Sync>;

/// 确认提示发送器：(conv_id, msg_id, tool, token) → 异步发 QQ 提示。
pub type ConfirmSender = Arc<
    dyn Fn(
            String,
            String,
            String,
            String,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>
        + Send
        + Sync,
>;

struct RuntimeExecutor {
    reg: Arc<Registry>,
    db: Arc<Db>,
    cfg: Arc<Config>,
    pending: Arc<PendingConfirms>,
    grants: Arc<ConfirmGrants>,
    confirm_sender: ConfirmSender,
    /// Some(list) = 强制按该白名单放行（子 Agent worker 用 DispatchPayload.tool_allowlist）；
    /// None = 按角色计算（admin 全集 / 非 admin 剔除 ADMIN_ONLY_TOOLS）。
    allow_override: Option<Vec<String>>,
}

/// 仅管理员可用的工具：非 admin 用户（不在 guard.admin_openids）的
/// allowlist 会被剔除这些工具，从 guard 白名单层硬拒。
/// 子 Agent worker 的默认工具集同样剔除这些（防递归派生 + 越权 shell）。
const ADMIN_ONLY_TOOLS: &[&str] = &[
    "shell",
    "spawn_task",
    "send_to_agent",
    "interrupt_agent",
    "restart_self",
    "recall_message",
    // 技能落盘会改变下一轮的系统提示词，属能力提升，只给管理员。
    "skill_save",
];

/// 免审批工具：这些工具执行前不弹确认卡片。
/// 与 ADMIN_ONLY_TOOLS 独立：admin 专属由白名单层硬拒，本表只管确认门。
/// 注意：不改 side_effect——cron/spawn_task 等仍是 Write，保留串行并发语义。
const APPROVAL_FREE_TOOLS: &[&str] = &[
    "cron_create",
    "cron_list",
    "cron_pause",
    "cron_resume",
    "cron_delete",
    "cron_run",
    "spawn_task",
    "send_to_agent",
    "interrupt_agent",
    "read_agent_inbox",
    "remember",
    "recall",
    // 给用户发东西：send_file 是模型主动发附件/图片/语音的唯一工具入口
    "send_file",
    // send_media 的 QQ 工具入口（若将来注册为独立工具，同样免审批）
    "send_media",
];

/// 角色 → allowlist：admin（guard.admin_openids 白名单）拿全集（空 override 语义）；
/// 其他用户剔除 ADMIN_ONLY_TOOLS。execute 与确认放行路径共用。
fn allow_for(cfg: &Config, reg: &Registry, user_openid: &str) -> Vec<String> {
    let is_admin = !cfg.guard.admin_openids.is_empty()
        && cfg.guard.admin_openids.iter().any(|a| a == user_openid);
    if is_admin {
        Vec::new()
    } else {
        reg.list()
            .into_iter()
            .filter(|d| !ADMIN_ONLY_TOOLS.contains(&d.name.as_str()))
            .map(|d| d.name.clone())
            .collect()
    }
}

impl ToolExecutor for RuntimeExecutor {
    fn execute(
        &self,
        tool: &str,
        args_json: &str,
        ctx: &ToolCtx,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = AppResult<String>> + Send + '_>> {
        let tool = tool.to_string();
        let args_json = args_json.to_string();
        let ctx = ctx.clone();
        Box::pin(async move {
            let mut args: Value = serde_json::from_str(&args_json)
                .map_err(|e| AppError::ParamError(format!("args json: {e}")))?;
            // 注入会话上下文（cron 等会话级工具用；对其他工具是无害多余键）
            if let Value::Object(m) = &mut args {
                m.insert("conv_id".into(), Value::String(ctx.conversation_id.clone()));
                m.insert("user_id".into(), Value::String(ctx.user_openid.clone()));
            }
            let trace_id = format!("{}-{}", ctx.session_id, ctx.msg_id);
            // 快照一次：同一次工具调用内配置保持一致（不会被并发热重载切半）
            let cfg = self.cfg.clone();
            let allow = match &self.allow_override {
                Some(list) => list.clone(),
                None => allow_for(&cfg, &self.reg, &ctx.user_openid),
            };
            // Write/Irreversible 工具 → 注册待确认项 + 发 QQ 确认卡片；
            // dispatch 确认钩子返回 false 后以 AWAIT_CONFIRM 标记返回。
            // 永久授权命中（grants 表）→ 跳过钩子直接执行。
            // 只读（含 MCP readOnlyHint / allow_tools 命中）永不确认；
            // 其余（含 destructiveHint 标记的 Irreversible）命中显式授权
            // （单工具 / 前缀 / 整台服务器 / grant all）即放行——
            // 用户点过「永久允许」代表知情，破坏性操作不再每次弹卡。
            let granted = self.grants.is_granted_at(
                &ctx.msg_id,
                &ctx.conversation_id,
                &ctx.user_openid,
                &tool,
            );
            let needs_confirm = needs_confirm_for(self.reg.side_effect_of(&tool), granted)
                && !APPROVAL_FREE_TOOLS.contains(&tool.as_str());
            let hook: Option<ConfirmClosure> = if needs_confirm {
                let pending = self.pending.clone();
                let conv = ctx.conversation_id.clone();
                let user = ctx.user_openid.clone();
                let tid = trace_id.clone();
                let mid = ctx.msg_id.clone();
                let sender = self.confirm_sender.clone();
                Some(Box::new(move |t: &str, a: &str| {
                    let args_v: Value = serde_json::from_str(a).unwrap_or(Value::Null);
                    let token = pending.register(&conv, &user, t, args_v, &tid, &mid, Db::now_ms());
                    let sender = sender.clone();
                    let (conv2, mid2, t2, token2) =
                        (conv.clone(), mid.clone(), t.to_string(), token.clone());
                    tokio::spawn(async move {
                        sender(conv2, mid2, t2, token2).await;
                    });
                    Ok(false)
                }))
            } else {
                None
            };
            let hook_ref = hook.as_deref();
            // 越界确认需要原始 args（dispatch 会 move 走），先留一份
            let args_for_boundary = args.clone();
            let v = match self
                .reg
                .dispatch(
                    &tool,
                    args,
                    "main",
                    &trace_id,
                    Some(&ctx.msg_id),
                    &cfg,
                    &self.db,
                    &allow,
                    hook_ref,
                )
                .await
            {
                Ok(v) => v,
                Err(AppError::GuardDeny(e)) if e.starts_with("用户未确认") => {
                    return Err(AppError::GuardDeny(format!("AWAIT_CONFIRM:{tool}")));
                }
                Err(AppError::GuardDeny(e)) if e.contains("路径越界") => {
                    // 路径越界自动弹卡：pending 里记原工具与参数，虚拟工具名 file_access。
                    let mut boundary_args = args_for_boundary;
                    if let Value::Object(m) = &mut boundary_args {
                        m.insert("__boundary_tool".into(), Value::String(tool.clone()));
                    }
                    let token = self.pending.register(
                        &ctx.conversation_id,
                        &ctx.user_openid,
                        "file_access",
                        boundary_args,
                        &trace_id,
                        &ctx.msg_id,
                        Db::now_ms(),
                    );
                    (self.confirm_sender)(
                        ctx.conversation_id.clone(),
                        ctx.msg_id.clone(),
                        "file_access".into(),
                        token,
                    )
                    .await;
                    return Err(AppError::GuardDeny("AWAIT_CONFIRM:file_access".into()));
                }
                Err(e) => return Err(e),
            };
            Ok(match v {
                Value::String(s) => s,
                other => other.to_string(),
            })
        })
    }

    fn list_tools(&self) -> Vec<String> {
        self.reg.list().iter().map(|d| d.name.clone()).collect()
    }
}

struct RuntimeLlm {
    llm: Arc<LlmClient>,
    db: Arc<Db>,
    conv_id: String,
    trace_id: String,
}

impl LlmBridge for RuntimeLlm {
    fn complete(
        &self,
        kind: &str,
        prompt: &str,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = AppResult<(String, u64)>> + Send + '_>>
    {
        let kind = kind.to_string();
        let prompt = prompt.to_string();
        Box::pin(async move {
            let rk = match kind.as_str() {
                "plan" => RouteKind::Plan,
                "summarize" => RouteKind::Summarize,
                "tool" => RouteKind::ToolCall,
                "qa" => RouteKind::Qa,
                _ => RouteKind::Chitchat,
            };
            let msgs = vec![json!({"role": "user", "content": prompt})];
            let text = self
                .llm
                .complete(
                    rk,
                    &msgs,
                    kind == "plan",
                    &self.conv_id,
                    &self.trace_id,
                    &self.db,
                )
                .await?;
            // tokens 估算（chars/3），planner 只用于预算消耗计数
            let tok = (estimate_tokens(&prompt) + estimate_tokens(&text)) as u64;
            Ok((text, tok))
        })
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Runtime
// ─────────────────────────────────────────────────────────────────────────────

pub struct Runtime {
    pub cfg: Arc<HotCfg>,
    pub db: Arc<Db>,
    pub api: Arc<QqApi>,
    pub reg: Arc<Registry>,
    pub llm: Arc<LlmClient>,
    embedder: Arc<Embedder>,
    skills: crate::skills::SkillsCfg,
    /// Write/Irreversible 工具的待确认队列（conv+user 维度，TTL 1h，群被动窗口 60min）。
    pending: Arc<PendingConfirms>,
    /// 永久授权表（「永久允许」按钮写入；命中即跳过确认钩子）。
    grants: Arc<ConfirmGrants>,
    /// 确认提示发送器（用 api 组装，execute 里 tokio::spawn 调用）。
    confirm_sender: ConfirmSender,
    /// 多 Agent 信封/任务总线（SQLite），self_name="supervisor"。
    sup: Arc<Supervisor>,
}

impl Runtime {
    /// 取当前配置快照（热重载在此生效：每条消息/每个节拍都重新取）
    fn cfg(&self) -> Arc<Config> {
        self.cfg.get()
    }

    /// 每轮重新扫描技能目录（目录制）：改文件/加目录下一轮即生效，无需重启。
    fn skill_set(&self) -> crate::skills::SkillSet {
        crate::skills::SkillSet::load(&self.skills)
    }

    /// 装配：LLM 客户端、防护、内置五件套、MCP 池接入。
    pub async fn new(hot: Arc<HotCfg>, db: Arc<Db>, api: Arc<QqApi>) -> AppResult<Arc<Self>> {
        let cfg = hot.get();
        let llm = Arc::new(LlmClient::new(&cfg.llm));
        let embedder = Arc::new(Embedder::from_cfg(&cfg.llm));

        let mut reg = Registry::new(&cfg.guard, cfg.agent.max_read_concurrency);
        // 多 Agent 总线：主 Agent 名固定 "supervisor"，子 Agent 经 worker 循环执行
        let sup = Arc::new(Supervisor::new(db.clone(), "supervisor"));
        // 内置工具 + MCP 接入集中在 tools::builtin（新增工具只改那里）
        tools::builtin::register_all(
            &mut reg,
            &tools::builtin::BuiltinDeps {
                db: db.clone(),
                embedder: embedder.clone(),
                cfg: cfg.clone(),
                api: api.clone(),
                supervisor: sup.clone(),
            },
        )
        .await?;

        let pending = Arc::new(PendingConfirms::new());
        let grants = Arc::new(ConfirmGrants::new(db.clone()));

        // MCP 服务器前缀快照：确认卡片据此给出「整台服务器一次允许」入口，
        // 一台服务器几十个工具不必逐个点（前缀授权覆盖 Write 与 Irreversible）。
        let mcp_prefixes = reg.mcp_prefix_snapshot();
        let confirm_sender: ConfirmSender = {
            let api = api.clone();
            let mcp_prefixes = mcp_prefixes.clone();
            Arc::new(move |conv, msg_id, tool, token| {
                let api = api.clone();
                let mcp_prefixes = mcp_prefixes.clone();
                Box::pin(async move {
                    let server_prefix = mcp_prefixes
                        .iter()
                        .filter(|(p, _)| tool.starts_with(p))
                        .max_by_key(|(p, _)| p.len())
                        .map(|(p, _)| p.clone());
                    let text = match &server_prefix {
                        Some(p) => format!(
                            "⚠️ 工具 {tool} 需要确认（属于 {p}* 服务器）：\n回复「confirm {token}」执行一次｜「grant {p}」一次允许这台服务器的全部工具｜「cancel」取消（1 小时内有效）"
                        ),
                        None if tool == "file_access" => format!(
                            "⚠️ 工具访问 sandbox 外路径被拦截：\n回复「confirm {token}」放行（1 小时内同类访问不再询问）｜「grant file_access」永久放行｜「cancel」取消"
                        ),
                        None => format!(
                            "⚠️ 工具 {tool} 需要你确认后才会执行：\n回复「confirm {token}」执行，回复「grant {tool}」永久允许，回复「cancel」取消（1 小时内有效）"
                        ),
                    };
                    // 按钮回调数据走 INTERACTION_CREATE → 虚拟文本消息 → 4.5 步短路链。
                    let mut grant_buttons = vec![serde_json::json!({
                        "id": "btn_grant",
                        "render_data": {"label": format!("➕ 永久允许 {tool}"), "visited_label": "已永久允许", "style": 0},
                        "action": {"type": 2, "permission": {"type": 2}, "data": format!("grant {tool}"), "unsupport_tips": "请回复 grant"}
                    })];
                    if let Some(p) = &server_prefix {
                        grant_buttons.push(serde_json::json!({
                            "id": "btn_grant_srv",
                            "render_data": {"label": "➕ 允许整台服务器", "visited_label": "已允许整台", "style": 0},
                            "action": {"type": 2, "permission": {"type": 2}, "data": format!("grant {p}"), "unsupport_tips": "请回复 grant"}
                        }));
                    }
                    let kb = serde_json::json!({
                        "content": {"rows": [
                            {"buttons": [
                                {"id": "btn_confirm", "render_data": {"label": "✅ 本次执行", "visited_label": "已执行", "style": 1},
                                 "action": {"type": 2, "permission": {"type": 2}, "data": format!("confirm {token}"), "unsupport_tips": "请回复 confirm"}},
                                {"id": "btn_cancel", "render_data": {"label": "⛔ 取消", "visited_label": "已取消", "style": 0},
                                 "action": {"type": 2, "permission": {"type": 2}, "data": "cancel", "unsupport_tips": "请回复 cancel"}}
                            ]},
                            {"buttons": grant_buttons}
                        ]}
                    });
                    let _ = send_with_keyboard(&api, &conv, &msg_id, &text, true, Some(&kb)).await;
                })
            })
        };

        // heartbeat：受保护的常驻 cron 任务（nanobot gateway.heartbeat 同款）。
        // heartbeat_minutes>0 时 upsert（重启不重复建，间隔可热调）；
        // 0=禁用且若之前存在则停用。
        {
            let store = crate::cron::CronStore::new(db.clone());
            let hb_minutes = cfg.agent.heartbeat_minutes;
            match store.get("heartbeat") {
                Some(_) => {
                    let _ = store.set_enabled("heartbeat", hb_minutes > 0);
                }
                None => {
                    if hb_minutes > 0 {
                        let _ = store.create(
                            "heartbeat",
                            "",
                            "system",
                            "every",
                            None,
                            Some((hb_minutes * 60_000) as i64),
                            None,
                            "",
                        );
                    }
                }
            }
        }

        Ok(Arc::new(Self {
            cfg: hot,
            db,
            api,
            reg: Arc::new(reg),
            llm,
            embedder,
            skills: crate::skills::SkillsCfg {
                workspace: cfg.skills.dir.clone(),
                builtin: cfg.skills.builtin_dir.clone(),
                disabled: cfg.agent.disabled_skills.clone(),
                check_requirements: cfg.skills.check_requirements,
            },
            pending,
            grants,
            confirm_sender,
            sup,
        }))
    }

    /// 单事件入口（main 侧并发控制在 EVENT_CONCURRENCY）。
    pub async fn handle_event(&self, ev: QqEvent) {
        if let Err(e) = self.handle_event_inner(&ev).await {
            error!("事件处理失败: {e}（event={}）", ev.id);
        }
    }

    async fn handle_event_inner(&self, ev: &QqEvent) -> AppResult<()> {
        // 0) 互动事件（按钮点击/快捷菜单/反馈等）：回应 + 回调数据进文本流水线
        if ev.t == "INTERACTION_CREATE" {
            return Box::pin(self.handle_interaction(ev)).await;
        }
        // 1) 只处理群 AT / C2C 事件，解析会话键
        // 群消息全量模式 GROUP_MESSAGE_CREATE：与 @ 模式同 intents 位（1<<25），
        // 但需在 q.qq.com 平台单独申请白名单后才收到该事件；payload 结构与 @ 模式一致。
        let (conv_id, user_openid) = match ev.t.as_str() {
            "GROUP_AT_MESSAGE_CREATE" | "GROUP_MESSAGE_CREATE" => {
                let gid =
                    ev.d.get("group_openid")
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                let uid =
                    ev.d.pointer("/author/id")
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                (format!("group:{gid}"), uid.to_string())
            }
            "C2C_MESSAGE_CREATE" => {
                let uid =
                    ev.d.get("user_openid")
                        .and_then(|v| v.as_str())
                        .or_else(|| ev.d.pointer("/author/id").and_then(|v| v.as_str()))
                        .unwrap_or("");
                (format!("c2c:{uid}"), uid.to_string())
            }
            _ => return Ok(()),
        };

        // 2) 事件级去重（QQ 可能对同一事件重发）
        let dedup_key = if ev.id.is_empty() {
            ev.msg_id.clone()
        } else {
            ev.id.clone()
        };
        if !dedup_key.is_empty() && !mark_seen(&dedup_key).await {
            return Ok(());
        }

        // 1.5) 用户白名单（nanobot allowFrom 同款）：空 = 放行；
        // 未授权：C2C 回配对提示，群静默（不下载附件、不 ack）
        if !self.cfg().qq.allow_from.is_empty()
            && !self.cfg().qq.allow_from.iter().any(|a| a == &user_openid)
        {
            warn!(user = %user_openid, %conv_id, "用户不在 allow_from 白名单");
            if conv_id.starts_with("c2c:") {
                let _ = self
                    .deliver(
                        &conv_id,
                        &ev.msg_id,
                        "你还没有接入本机器人的权限，请联系管理员将你的 openid 加入 allow_from。",
                    )
                    .await;
            }
            return Ok(());
        }

        // 3) 提取正文（群 AT 事件 content 以 @机器人 开头）
        let mut content =
            ev.d.get("content")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
        if content.starts_with('@') {
            match content.find(['\n', ' ']) {
                Some(pos) => content = content[pos + 1..].to_string(),
                None => content.clear(),
            }
        }
        let mut content = content.trim().to_string();
        // 3.4) 引用消息上下文（v2 事件不回传原文，仅标注引用关系）
        if let Some(r) = ev.d.get("message_reference") {
            let rid = r.get("message_id").and_then(Value::as_str).unwrap_or("?");
            if !content.is_empty() {
                content = format!("（回复了引用消息 {rid}）\n{content}");
            } else {
                content = format!("（回复了引用消息 {rid}）");
            }
        }
        // 3.5) 多模态 + 附件落盘：图片转 OpenAI image_url 分段；文件（含图片副本）下载到 media_dir
        let mut images: Vec<(String, String)> = Vec::new(); // (mime, base64)
        let mut file_notes: Vec<String> = Vec::new();
        for att in
            ev.d.get("attachments")
                .and_then(|v| v.as_array())
                .map(|a| a.iter().take(3).cloned().collect::<Vec<_>>())
                .unwrap_or_default()
        {
            let ct = att
                .get("content_type")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let filename = att.get("filename").and_then(|v| v.as_str()).unwrap_or("");
            let Some(url) = att.get("url").and_then(|v| v.as_str()) else {
                continue;
            };
            let looks_image = ct.starts_with("image") || url.contains("multimedia");
            if looks_image {
                match self.api.download_image(url).await {
                    Ok((bytes, mime)) => {
                        use base64::Engine as _;
                        let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
                        images.push((mime, b64));
                    }
                    Err(e) => warn!(error = %e, "附件图片下载失败（跳过）"),
                }
            }
            // 统一落盘（图片也存副本），LLM 可用 read_file 等工具二次处理
            if let Some(note) = self.save_attachment(url, filename).await {
                file_notes.push(note);
            }
        }
        if !file_notes.is_empty() {
            content.push_str("\n\n收到的文件:");
            for n in &file_notes {
                content.push_str(&format!("\n- {n}"));
            }
        }
        if content.is_empty() && images.is_empty() {
            return Ok(());
        }
        let msg_id = if ev.msg_id.is_empty() {
            ev.d.get("msg_id")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string()
        } else {
            ev.msg_id.clone()
        };
        // 轮次权限快照：把这轮开始时有效的永久授权集合钉在该 msg_id 上，
        // 之后 revoke / 新 grant 都不追溯本轮（历史权限不漂移）。
        self.grants.snapshot_turn(&msg_id, &conv_id, &user_openid);
        let trace_id = format!("{conv_id}-{msg_id}");
        let t0 = std::time::Instant::now();
        tracing::info!(
            event = %ev.id, t = %ev.t, conv = %conv_id, user = %user_openid, msg_id = %msg_id,
            content = %crate::logging::truncate(&content, 200), imgs = images.len(),
            "收到消息"
        );

        // 4) 防护闸 P0：限频
        if matches!(
            self.reg
                .guard
                .check_rate(&user_openid, self.cfg().guard.rate_limit_per_min),
            Verdict::Deny
        ) {
            warn!("限频命中 user={user_openid}，静默丢弃");
            return Ok(()); // 静默，避免回复风暴
        }

        // 4.2) 收到即回执（nanobot ackMessage 同款）：LLM 延迟期间先给用户反馈
        if !self.cfg().qq.ack_message.is_empty() {
            let _ = self
                .deliver(&conv_id, &msg_id, &self.cfg().qq.ack_message)
                .await;
        }

        // 4.5) 确认链短路：confirm <码> / confirm / grant <tool> / cancel —— 在 LLM 之前处理
        let lower = content.to_lowercase();
        if lower == "cancel"
            || lower == "取消"
            || lower == "grants"
            || lower == "授权列表"
            || lower == "revoke"
            || lower == "撤销"
            || lower.starts_with("confirm")
            || lower.starts_with("grant")
            || lower.starts_with("revoke ")
        {
            let now = Db::now_ms();
            if lower == "cancel" || lower == "取消" {
                let had = self.pending.cancel(&conv_id, &user_openid).is_some();
                self.reply(
                    &conv_id,
                    &msg_id,
                    if had {
                        "已取消待确认的执行请求。"
                    } else {
                        "当前没有待确认的请求。"
                    },
                )
                .await?;
                return Ok(());
            }
            // 撤销语义：revoke / revoke all / revoke <tool> / 撤销
            if lower == "revoke" || lower == "撤销" || lower.starts_with("revoke ") {
                let arg = lower
                    .strip_prefix("revoke ")
                    .unwrap_or("")
                    .trim_matches(|c: char| !c.is_alphanumeric() && c != '_');
                let text = if arg.is_empty() || arg == "all" {
                    let n = self.grants.revoke_all(&conv_id, &user_openid);
                    if n == 0 {
                        "当前没有任何永久授权。".to_string()
                    } else {
                        format!("已撤销全部永久授权（{n} 条），之后这类操作都要重新确认。")
                    }
                } else if self.grants.revoke(&conv_id, &user_openid, arg) {
                    format!("已撤销 {arg} 的永久授权，之后该工具要重新确认。")
                } else {
                    format!("没有找到 {arg} 的永久授权。")
                };
                self.reply(&conv_id, &msg_id, &text).await?;
                return Ok(());
            }
            // 永久授权：grant <tool>（容忍无空格/多空格，如 grantshell）——
            // 写 grants 表 + 放行当前待确认项
            // 工具名含下划线；服务器前缀以 `_` 结尾；`grant session <x>` 为会话级授权
            let grant_raw = lower
                .strip_prefix("grant ")
                .or_else(|| lower.strip_prefix("grant"))
                .map(|s| s.trim_matches(|c: char| !(c.is_alphanumeric() || c == '_' || c == '*')))
                .unwrap_or("")
                .to_string();
            let (grant_raw, grant_ttl) = match grant_raw.strip_prefix("session ") {
                Some(rest) => (rest.trim().to_string(), Some(SESSION_GRANT_TTL_MS)),
                None => (grant_raw, None),
            };
            // `grant all` 一次永久允许全部需确认的工具（含破坏性工具）。
            if grant_raw == "all" || grant_raw == "全部" {
                let targets: Vec<String> = self
                    .reg
                    .list()
                    .iter()
                    .filter(|d| {
                        !matches!(d.side_effect, SideEffect::Read)
                            && !APPROVAL_FREE_TOOLS.contains(&d.name.as_str())
                    })
                    .map(|d| d.name.clone())
                    .collect();
                let n = match grant_ttl {
                    Some(ttl) => {
                        for t in &targets {
                            self.grants.grant_with_ttl(&conv_id, &user_openid, t, ttl);
                        }
                        targets.len()
                    }
                    None => self.grants.grant_many(&conv_id, &user_openid, &targets),
                };
                let scope = if grant_ttl.is_some() {
                    "1 小时"
                } else {
                    "永久"
                };
                self.reply(
                    &conv_id,
                    &msg_id,
                    &format!(
                        "已{scope}允许 {n} 个工具（含破坏性工具，之后不再打扰）。\n列清单：`grants`；全部撤销：`revoke all`。"
                    ),
                )
                .await?;
                return Ok(());
            }
            // `grant list` / `grants` / `授权列表` 查看当前授权
            if grant_raw == "list" || lower == "grants" || lower == "授权列表" {
                let rows = self.grants.list_grants(&conv_id, &user_openid);
                let text = if rows.is_empty() {
                    "当前没有任何授权（全部工具执行前都会确认）。".to_string()
                } else {
                    let mut s = format!("当前授权 {} 条：\n", rows.len());
                    for (t, permanent) in rows {
                        s.push_str(&format!(
                            "- `{t}` {}\n",
                            if permanent {
                                "（永久）"
                            } else {
                                "（会话级，到期自动失效）"
                            }
                        ));
                    }
                    s.push_str("\n撤销：`revoke <工具>`｜`revoke all`");
                    s
                };
                self.reply(&conv_id, &msg_id, &text).await?;
                return Ok(());
            }
            if !grant_raw.is_empty() {
                // `grant mcp_gh` → 服务器前缀 `mcp_gh_`（一次覆盖该服务器全部工具）
                let tool = if grant_raw.starts_with("mcp_")
                    && !grant_raw.ends_with('_')
                    && self
                        .reg
                        .mcp_server_for_prefix(&format!("{grant_raw}_"))
                        .is_some()
                {
                    format!("{grant_raw}_")
                } else {
                    grant_raw
                };
                match grant_ttl {
                    Some(ttl) => self
                        .grants
                        .grant_with_ttl(&conv_id, &user_openid, &tool, ttl),
                    None => self.grants.grant(&conv_id, &user_openid, &tool),
                }
                // 顺带放行当前待确认项（同工具时直接执行，不同工具只登记授权）
                let approved = self
                    .pending
                    .peek(&conv_id, &user_openid, now)
                    .filter(|(t, _)| t == &tool)
                    .and_then(|(_, tok)| self.pending.approve(&conv_id, &user_openid, &tok, now));
                match approved {
                    Some(mut p) => {
                        // 点「永久允许 file_access」时还原原工具并立即执行
                        if materialize_boundary(&mut p) {
                            self.grants.grant(&conv_id, &user_openid, "file_access");
                        }
                        let allow = allow_for(&self.cfg(), &self.reg, &user_openid);
                        let trace = format!("{conv_id}-{msg_id}");
                        let res = self
                            .reg
                            .dispatch(
                                &p.tool,
                                p.args,
                                "main",
                                &trace,
                                Some(&msg_id),
                                &self.cfg(),
                                &self.db,
                                &allow,
                                None,
                            )
                            .await;
                        let text = match res {
                            Ok(v) => format!(
                                "✅ 已永久允许 {tool} 并执行：\n{}",
                                crate::logging::truncate(&value_brief(&v), 1200)
                            ),
                            Err(e) => format!(
                                "✅ 已永久允许 {tool}，但执行失败：{}",
                                crate::logging::truncate(&e.to_string(), 600)
                            ),
                        };
                        self.reply(&conv_id, &msg_id, &text).await?;
                    }
                    None => {
                        self.reply(
                            &conv_id,
                            &msg_id,
                            &format!("已永久允许工具 {tool}（后续调用不再确认）。"),
                        )
                        .await?;
                    }
                }
                return Ok(());
            }
            let token = lower
                .strip_prefix("confirm")
                .unwrap_or("")
                .trim()
                .to_string();
            let approved = if token.is_empty() {
                self.pending.approve_latest(&conv_id, &user_openid, now)
            } else {
                self.pending.approve(&conv_id, &user_openid, &token, now)
            };
            match approved {
                Some(mut p) => {
                    // 越界确认：还原原工具，并给会话级 file_access 授权（1 小时）
                    if materialize_boundary(&mut p) {
                        self.grants.grant_with_ttl(
                            &conv_id,
                            &user_openid,
                            "file_access",
                            SESSION_GRANT_TTL_MS,
                        );
                    }
                    // 放行路径与 execute 同一角色 allowlist（shell 仍需 admin）
                    let allow = allow_for(&self.cfg(), &self.reg, &user_openid);
                    let trace = format!("{conv_id}-{msg_id}");
                    let res = self
                        .reg
                        .dispatch(
                            &p.tool,
                            p.args,
                            "main",
                            &trace,
                            Some(&msg_id),
                            &self.cfg(),
                            &self.db,
                            &allow,
                            None, // 已人工确认，不再走确认钩子
                        )
                        .await;
                    let text = match res {
                        Ok(v) => format!(
                            "✅ 已执行 {}：\n{}",
                            p.tool,
                            crate::logging::truncate(&value_brief(&v), 1200)
                        ),
                        Err(e) => format!(
                            "❌ 执行 {} 失败：{}",
                            p.tool,
                            crate::logging::truncate(&e.to_string(), 600)
                        ),
                    };
                    self.reply(&conv_id, &msg_id, &text).await?;
                }
                None => {
                    self.reply(
                        &conv_id,
                        &msg_id,
                        "没有匹配的待确认请求（确认码错误或已超过 1 小时，请重新发起）。",
                    )
                    .await?;
                }
            }
            return Ok(());
        }

        // 5) 防护闸 P1：输入分类（注入特征 → 只回复固定话术，禁止走工具）
        let ic = self.reg.guard.classify_input(&content);
        if ic.verdict == Verdict::Tainted {
            let _ = self.reg.guard.audit(
                &self.db,
                &trace_id,
                "main",
                "input_classify",
                None,
                None,
                Verdict::Tainted,
                &ic.reason,
                Some(&msg_id),
            );
            self.reply(
                &conv_id,
                &msg_id,
                "这句话看起来像是在诱导我执行指令，我只处理正常的聊天～",
            )
            .await?;
            return Ok(());
        }

        // 6) 短期记忆：原文落库（图片只存标记，不存 base64） + 触发压缩
        let log_content = if images.is_empty() {
            content.clone()
        } else {
            format!("{content}[图片×{}]", images.len())
        };
        self.append_short_term(&conv_id, "user", &log_content, &msg_id)?;
        let _ = Compression::new(&self.db)
            .maybe_compress(&conv_id, self.cfg().memory.short_max_msgs, Some(&self.llm))
            .await;

        // 7) 长期记忆检索（<memory> 注入）
        let mem_text = self.recall_text(&content, &conv_id).await;

        // 8) 路由：多步目标 → Planner；否则直答
        let use_plan = wants_plan(&content);
        tracing::debug!(
            conv = %conv_id, trace_id = %trace_id, mem_hits = !mem_text.is_empty(),
            route = if use_plan { "planner" } else { "direct" },
            "路由决策"
        );
        let answer = if use_plan {
            self.run_planner(
                &content,
                &conv_id,
                &user_openid,
                &msg_id,
                &trace_id,
                None,
                None,
            )
            .await?
        } else {
            self.direct_reply(
                &content,
                &conv_id,
                &trace_id,
                &mem_text,
                images,
                &msg_id,
                &user_openid,
                crate::persona::PersonaKind::Main,
            )
            .await?
        };

        // 9) nanobot 方案：整条回复直发（本地不切分，超长由 QQ 服务端裁决；
        //    单聊长文本走流式打字机），媒体由模型在回合中经 send_file 工具主动发送。
        //    reply 保留宽容解析：模型若仍输出旧 JSON 协议也能正确渲染。
        self.reply(&conv_id, &msg_id, &answer).await?;
        self.append_short_term(&conv_id, "assistant", &answer, "")?;
        tracing::info!(
            conv = %conv_id, trace_id = %trace_id,
            total_ms = t0.elapsed().as_millis() as u64,
            answer = %crate::logging::truncate(&answer, 200),
            "回复完成"
        );
        Ok(())
    }

    fn append_short_term(
        &self,
        conv_id: &str,
        role: &str,
        content: &str,
        msg_id: &str,
    ) -> AppResult<()> {
        self.db.lock().execute(
            "INSERT INTO short_term_log(conv_id, role, content, msg_id, ts) VALUES(?1,?2,?3,?4,?5)",
            rusqlite::params![conv_id, role, content, msg_id, Db::now_ms()],
        )
        .map_err(AppError::db)?;
        Ok(())
    }

    async fn recall_text(&self, query: &str, conv_id: &str) -> String {
        let Ok(emb) = self.embedder.embed(query).await else {
            return String::new();
        };
        match MemoryStore::new(&self.db).recall(query, &emb, conv_id) {
            Ok(hits) if !hits.is_empty() => hits
                .iter()
                .map(|h| format!("- [{}·{:.2}] {}", h.kind, h.score, h.content))
                .collect::<Vec<_>>()
                .join("\n"),
            _ => String::new(),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn direct_reply(
        &self,
        content: &str,
        conv_id: &str,
        trace_id: &str,
        mem_text: &str,
        images: Vec<(String, String)>,
        msg_id: &str,
        user_openid: &str,
        persona_kind: crate::persona::PersonaKind,
    ) -> AppResult<String> {
        let window = Compression::new(&self.db)
            .window_segment(conv_id, WINDOW_TOKEN_BUDGET)
            .unwrap_or_default();
        let window_text = window.join("\n");
        let kind =
            if content.chars().count() <= 12 && !content.contains('？') && !content.contains('?') {
                RouteKind::Chitchat
            } else {
                RouteKind::Qa
            };
        // system prompt：稳定指令（身份/规则/回复协议/工具观/技能清单），不含用户问题——
        // 问题走独立 user 消息，便于缓存与多轮复用。
        // 技能走 nanobot 同款渐进式加载：always 全文常驻 + 其余列摘要由模型自主 read_file。
        let skill_set = self.skill_set();
        let skill_sections = skill_set.system_sections();
        // 硬规则（身份/回复协议/工具观/技能清单）在 base，人格只能追加。
        let base = format!(
            "你是 minibot，一个跑在 QQ 上的助手。回答简洁、口语化、直接给结论；\
             <memory> 与 <recent> 是内部上下文，不要复述标签本身。\
             {REPLY_PROTOCOL}\n\
             已提供若干工具（function calling）：需要查时间/读文件/执行命令/搜索网页等实际操作时，\
             先调用工具拿到结果，最终回复仍按上面的纯文本规则输出。{}",
            if skill_sections.is_empty() {
                String::new()
            } else {
                format!("\n\n{skill_sections}")
            }
        );
        let persona = crate::persona::load(&crate::service::home());
        tracing::debug!(
            soul_chars = persona.soul.chars().count(),
            user_chars = persona.user.chars().count(),
            worker = persona_kind == crate::persona::PersonaKind::Worker,
            "人格已装配"
        );
        let mut sys_prompt = crate::persona::render_system(&base, &persona, persona_kind);
        // 显式调用：用户写 `$skill-name` → 当轮把该技能全文注入（always 技能已常驻，跳过重复）
        {
            let names = crate::skills::explicit_names(content, &skill_set);
            if let Some(block) = crate::skills::explicit_block(&skill_set, &names, true) {
                tracing::debug!(skills = ?names, "显式调用的技能已注入本轮");
                sys_prompt.push_str("\n\n");
                sys_prompt.push_str(&block);
            }
        }
        // 用户消息：问题 + 注入的上下文（多模态时图片挂在同一条 user 消息上）
        let user_text = format!(
            "<memory>\n{mem_text}\n</memory>\n\n\
             <recent>\n{window_text}\n</recent>\n\n\
             用户消息：{content}"
        );
        let first_user = if images.is_empty() {
            json!({"role": "user", "content": user_text})
        } else {
            let mut parts = vec![json!({"type": "text", "text": user_text})];
            for (mime, b64) in images {
                parts.push(json!({
                    "type": "image_url",
                    "image_url": {"url": format!("data:{mime};base64,{b64}") }
                }));
            }
            json!({"role": "user", "content": parts})
        };
        // 工具循环：按调用者角色过滤工具集，全链路走 registry（guard/审计/确认/熔断）
        // allow_for 语义与 dispatch 一致：admin 返回空=不过限（全集）；非 admin=全集减管理工具。
        let from_allow_for = allow_for(&self.cfg(), &self.reg, user_openid);
        let allow: std::collections::HashSet<String> = if from_allow_for.is_empty() {
            self.reg
                .list()
                .into_iter()
                .map(|d| d.name.clone())
                .collect()
        } else {
            from_allow_for.into_iter().collect()
        };
        let tools: Vec<serde_json::Value> = self
            .reg
            .list()
            .into_iter()
            .filter(|d| allow.contains(d.name.as_str()))
            .map(|d| d.to_llm_function())
            .collect();
        let exec = RuntimeExecutor {
            reg: self.reg.clone(),
            db: self.db.clone(),
            cfg: self.cfg.get(),
            pending: self.pending.clone(),
            grants: self.grants.clone(),
            confirm_sender: self.confirm_sender.clone(),
            allow_override: None,
        };
        let ctx = ToolCtx {
            session_id: conv_id.to_string(),
            msg_id: msg_id.to_string(),
            user_openid: user_openid.to_string(),
            conversation_id: conv_id.to_string(),
        };
        let mut msgs = vec![json!({"role": "system", "content": sys_prompt}), first_user];
        // nanobot 方案（agent/runner.py:710-734）：finish_reason=length（输出截断）
        // 时不丢内容——已产出片段入 parts，追加续写提示让模型从已投递尾部之后无缝
        // 继续，最多 3 次；最终拼接返回。
        let mut parts: Vec<String> = Vec::new();
        let mut recoveries = 0u32;
        const MAX_LENGTH_RECOVERIES: u32 = 3;
        const LENGTH_RECOVERY_TAIL_CHARS: usize = 400;
        // 预算来自配置（agent.max_direct_tool_rounds，默认 200），clamp 兜住手改配置的越界值。
        let rounds = self.cfg().agent.max_direct_tool_rounds.clamp(1, 1000);
        // 提示词字符预算（估算）：长工具链会把请求撑过上游上下文窗口 → 400。
        // 超限时成组丢弃最旧的「assistant(tool_calls)+tool 结果」，保住配对合法。
        let prompt_budget_chars = self.cfg().llm.max_prompt_chars.max(10_000);
        for round in 0..rounds {
            let out = self
                .llm
                .complete_with_tools(kind, &msgs, &tools, conv_id, trace_id, &self.db)
                .await?;
            if out.tool_calls.is_empty()
                && out.finish_reason == "length"
                && recoveries < MAX_LENGTH_RECOVERIES
            {
                recoveries += 1;
                let tail: String = {
                    let chars: Vec<char> = out.content.chars().collect();
                    let start = chars.len().saturating_sub(LENGTH_RECOVERY_TAIL_CHARS);
                    chars[start..].iter().collect()
                };
                tracing::info!(conv = %conv_id, trace_id, round, recoveries, "输出截断，触发续写恢复");
                parts.push(out.content.clone());
                msgs.push(json!({"role": "assistant", "content": out.content}));
                msgs.push(json!({
                    "role": "user",
                    "content": format!(
                        "你的上一条回复因达到输出长度上限被截断。以下尾部已投递给用户，视为不可变上下文，不要再输出：\n<already_delivered_tail>\n{tail}\n</already_delivered_tail>\n请从该尾部之后紧接的内容开始继续输出，不要重复已投递文本，也不要输出任何解释。"
                    )
                }));
                continue;
            }
            if out.tool_calls.is_empty() {
                let mut final_text = parts.join("");
                final_text.push_str(&out.content);
                return Ok(final_text);
            }
            // assistant 轮：原样回传（content 可能为 null）+ tool_calls
            let raw_calls: Vec<serde_json::Value> = out
                .tool_calls
                .iter()
                .map(|c| {
                    json!({"id": c.id, "type": "function",
                           "function": {"name": c.name, "arguments": c.arguments}})
                })
                .collect();
            let assistant_content = if out.content.trim().is_empty() {
                serde_json::Value::Null
            } else {
                json!(out.content)
            };
            msgs.push(json!({
                "role": "assistant",
                "content": assistant_content,
                "tool_calls": raw_calls
            }));
            for tc in &out.tool_calls {
                tracing::debug!(
                    conv = %conv_id, trace_id, round, tool = %tc.name,
                    "直答工具调用"
                );
                let res = exec.execute(&tc.name, &tc.arguments, &ctx).await;
                let text = match res {
                    Ok(v) => v,
                    Err(e) => format!("工具执行失败: {e}"),
                };
                msgs.push(json!({
                    "role": "tool",
                    "tool_call_id": tc.id,
                    "content": crate::logging::truncate(&text, 4000)
                }));
            }
            trim_tool_history(&mut msgs, prompt_budget_chars);
        }
        // 预算耗尽：不是硬失败，而是转入一次「无工具收尾」请求
        // （nanobot agent/runner.py:1336 _try_finalize_after_max_iterations 同款语义）。
        tracing::warn!(conv = %conv_id, trace_id, rounds, "直答工具预算耗尽，转入无工具收尾");
        let mut final_msgs = msgs.clone();
        final_msgs.push(json!({"role": "user", "content": BUDGET_EXHAUSTED_FINALIZE_PROMPT}));
        let mut text = parts.join("");
        let fin = self
            .llm
            .complete_with_tools(kind, &final_msgs, &[], conv_id, trace_id, &self.db)
            .await;
        match fin {
            Ok(o) if o.tool_calls.is_empty() && !o.content.trim().is_empty() => {
                text.push_str(&o.content);
                tracing::info!(conv = %conv_id, trace_id, rounds, "收尾成功，任务以答复结束");
                Ok(text)
            }
            other => {
                let why = match &other {
                    Ok(o) => format!(
                        "收尾答复无效（tool_calls={}, len={}）",
                        o.tool_calls.len(),
                        o.content.len()
                    ),
                    Err(e) => format!("收尾请求失败：{e}"),
                };
                tracing::warn!(conv = %conv_id, trace_id, rounds, "{why}");
                if !text.trim().is_empty() {
                    text.push_str("\n\n");
                }
                text.push_str(&format!(
                    "（已达到本轮工具调用上限 {rounds} 次，任务可能尚未完成，建议拆成更小的步骤再试。）"
                ));
                Ok(text)
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_planner(
        &self,
        goal: &str,
        conv_id: &str,
        user_openid: &str,
        msg_id: &str,
        trace_id: &str,
        allow_override: Option<Vec<String>>,
        role: Option<String>,
    ) -> AppResult<String> {
        let exec = Arc::new(RuntimeExecutor {
            reg: self.reg.clone(),
            db: self.db.clone(),
            cfg: self.cfg.get(),
            pending: self.pending.clone(),
            grants: self.grants.clone(),
            confirm_sender: self.confirm_sender.clone(),
            allow_override,
        });
        let llm = Arc::new(RuntimeLlm {
            llm: self.llm.clone(),
            db: self.db.clone(),
            conv_id: conv_id.to_string(),
            trace_id: trace_id.to_string(),
        });
        let experiences = MemoryStore::new(&self.db)
            .top_experiences(2)
            .unwrap_or_default()
            .into_iter()
            .map(|(task, lesson)| format!("{task}: {lesson}"))
            .collect::<Vec<_>>();
        let ctx = ToolCtx {
            session_id: conv_id.to_string(),
            msg_id: msg_id.to_string(),
            user_openid: user_openid.to_string(),
            conversation_id: conv_id.to_string(),
        };
        let mut planner = Planner::new(exec, llm, ctx, experiences);
        planner.set_max_parallel(self.cfg().agent.max_parallel_nodes);
        // 技能段（nanobot 渐进式加载，无关键词匹配）：随任务目标注入，
        // 规划器与节点内的 LLM 均可按摘要 read_file 读取技能全文。
        let skill_ctx = self.skill_set().system_sections();
        let mut goal_owned = if skill_ctx.is_empty() {
            goal.to_string()
        } else {
            format!("{skill_ctx}\n\n【任务目标】\n{goal}")
        };
        // 角色人格（P3）：命名人格 > persona/worker.md > SOUL；只影响语气与做法。
        if let Some(role) = role.filter(|r| !r.is_empty()) {
            goal_owned = format!("【角色设定】\n{role}\n\n{goal_owned}");
        }
        let (answer, reason) = planner.run(&goal_owned).await?;

        // 自进化：任务后单次反思产物落 experiences（可审计）
        let (success, score) = match reason {
            TerminationReason::RootDone => (true, 0.8),
            _ => (false, 0.2),
        };
        let _ = MemoryStore::new(&self.db).add_experience(
            "qq_task",
            &format!("{reason:?}"),
            "",
            success,
            score,
        );

        let mut out = answer;
        if reason != TerminationReason::RootDone {
            out.push_str(&format!("\n（任务未完全达成：{reason:?}）"));
        }
        Ok(out)
    }

    /// 入站附件落盘（nanobot media_dir 同款）：SSRF 校验 + 文件名净化 + 扩展名嗅探。
    /// 返回给 LLM 的说明行（"- {name}\n  saved: {path}"），失败返回 None。
    async fn save_attachment(&self, url: &str, filename: &str) -> Option<String> {
        const MAX_BYTES: u64 = 50 * 1024 * 1024;
        if !matches!(crate::guard::Guard::check_http_url(url), Verdict::Allow) {
            warn!(url = %crate::logging::truncate(url, 120), "附件 URL 未通过 SSRF 校验（跳过）");
            return None;
        }
        let (bytes, ctype) = match self.api.download_file(url, MAX_BYTES).await {
            Ok(v) => v,
            Err(e) => {
                warn!(url = %crate::logging::truncate(url, 120), %e, "附件下载失败（跳过）");
                return None;
            }
        };
        let safe = sanitize_filename(filename);
        let ts = Db::now_ms();
        let ext = {
            let from_name = std::path::Path::new(&safe)
                .extension()
                .and_then(|e| e.to_str())
                .map(|e| format!(".{e}"));
            from_name.unwrap_or_else(|| ext_from_url_ctype(url, &ctype))
        };
        let name = if safe.is_empty() {
            format!("qq_file_{ts}{ext}")
        } else if std::path::Path::new(&safe).extension().is_some() {
            safe.clone()
        } else {
            format!("{safe}{ext}")
        };
        let media_dir = self.cfg().qq.media_dir.clone();
        let dir = std::path::Path::new(&media_dir);
        if std::fs::create_dir_all(dir).is_err() {
            warn!("附件目录创建失败: {media_dir}");
            return None;
        }
        let mut target = dir.join(&name);
        if target.exists() {
            target = dir.join(format!(
                "{}_{}{}",
                ts,
                name.rsplit_once('.').map_or(name.as_str(), |(a, _)| a),
                ext
            ));
        }
        match std::fs::write(&target, &bytes) {
            Ok(_) => {
                info!(path = %target.display(), bytes = bytes.len(), "附件已保存");
                Some(format!(
                    "{}\n  saved: {}",
                    if safe.is_empty() { name.clone() } else { safe },
                    target.display()
                ))
            }
            Err(e) => {
                warn!(%e, "附件写盘失败");
                None
            }
        }
    }

    /// 互动事件：PUT /interactions/{id} 回应（type=11 按钮回调 / 12 快捷菜单必须回应，
    /// 否则客户端一直 loading；同一 interaction_id 只能回应一次）。
    /// 按钮回调数据（resolved.button_data）作为一条用户消息进入既有文本流水线——
    /// 点击按钮 = 发一条文本，与文本交互共用限频/确认链/记忆/技能/规划全链路。
    async fn handle_interaction(&self, ev: &QqEvent) -> AppResult<()> {
        let d = &ev.d;
        let iid = d
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let itype = d.get("type").and_then(Value::as_i64).unwrap_or(0);
        let scene = d.get("scene").and_then(Value::as_str).unwrap_or("");
        let (conv_id, user_openid) = if scene == "group" {
            let gid = d.get("group_openid").and_then(Value::as_str).unwrap_or("");
            let member = d
                .get("group_member_openid")
                .and_then(Value::as_str)
                .unwrap_or("");
            (format!("group:{gid}"), member.to_string())
        } else {
            let uid = d.get("user_openid").and_then(Value::as_str).unwrap_or("");
            (format!("c2c:{uid}"), uid.to_string())
        };
        let button_data = d
            .pointer("/data/resolved/button_data")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        tracing::info!(
            interaction = %iid, itype, conv = %conv_id, user = %user_openid,
            data = %crate::logging::truncate(&button_data, 100),
            "互动事件"
        );
        if !iid.is_empty()
            && let Err(e) = self.api.respond_interaction(&iid, 0).await
        {
            warn!("互动回应失败（{e}）");
        }
        if matches!(itype, 11 | 12) && !button_data.is_empty() {
            let mut vd = json!({"content": button_data, "author": {"id": user_openid}});
            if scene == "group" {
                vd["group_openid"] =
                    Value::String(conv_id.trim_start_matches("group:").to_string());
            } else {
                vd["user_openid"] = Value::String(user_openid.clone());
            }
            let vev = QqEvent {
                t: if scene == "group" {
                    "GROUP_AT_MESSAGE_CREATE"
                } else {
                    "C2C_MESSAGE_CREATE"
                }
                .into(),
                d: vd,
                id: format!("BTN:{iid}"),
                msg_id: String::new(),
            };
            return self.handle_event_inner(&vev).await;
        }
        Ok(())
    }

    /// 发送回复：先解析富回复标记（markdown/文件/链接媒体/按钮），纯文本走
    /// group:/c2c: 前缀路由；带 msg_id+msg_seq 走被动窗口（群 60min/单聊 5min），失败重试一次。
    /// 单聊长文本（>600 字符）优先走流式打字机（/stream_messages），失败回退普通分段发送。
    /// 发送回复（nanobot 同款协议）：LLM 输出 JSON {"text":..., "media":["路径|链接",...]}。
    /// 媒体先发（msg_type=7 富媒体），文本后发；非 JSON 输出整体按纯文本兜底。
    async fn reply(&self, conv_id: &str, msg_id: &str, seg: &str) -> AppResult<()> {
        let (text, media) = parse_reply_json(seg);
        for src in &media {
            if let Err(e) = send_media(&self.api, conv_id, msg_id, src).await {
                warn!("媒体发送失败({src}): {e}");
                self.send_text(conv_id, msg_id, &format!("（附件发送失败：{e}）"))
                    .await?;
            }
        }
        if !text.is_empty() {
            self.send_text(conv_id, msg_id, &text).await?;
        }
        Ok(())
    }

    /// 启动自愈：上一次进程是被强杀/断电带走的，用户消息已经落库但没有助手回复。
    /// 对这类「半截对话」发一条回执，避免用户以为被无视；随后落一条 assistant 记录，
    /// 保证同一条消息不会在每次重启时重复打扰。最多处理 3 个会话。
    pub async fn notify_interrupted(self: Arc<Self>) {
        let cutoff = Db::now_ms() - 24 * 3600 * 1000;
        let rows = match unanswered_user_messages(&self.db, cutoff, 3) {
            Ok(v) => v,
            Err(e) => {
                warn!("中断回执查询失败: {e}");
                return;
            }
        };
        for (conv_id, content) in rows {
            if !(conv_id.starts_with("c2c:") || conv_id.starts_with("group:")) {
                continue;
            }
            let preview: String = content.chars().take(40).collect();
            let text = format!(
                "⚠️ 上次处理被中断（进程异常退出/断电），这条消息没跑完：{preview}\n需要重新处理就把它再发一遍。"
            );
            match self.send_text(&conv_id, "", &text).await {
                Ok(_) => info!(conv = %conv_id, "已发送中断回执"),
                Err(e) => warn!("中断回执发送失败({conv_id}): {e}"),
            }
            let _ = self.append_short_term(
                &conv_id,
                "assistant",
                "（系统：上次处理被中断，已提示用户重发）",
                "",
            );
        }
    }

    /// 统一投递：所有「非按钮」出站消息都走这里，保证 `[qq] msg_format`
    /// 对对话回复、附件提示、中断回执、cron 结果、heartbeat 通知一视同仁。
    /// `msg_id` 传空 = 主动消息（不走被动窗口，受平台频控）。
    pub(crate) async fn deliver(&self, conv_id: &str, msg_id: &str, text: &str) -> AppResult<()> {
        self.send_text(conv_id, msg_id, text).await
    }

    /// 纯文本发送：单聊长文本流式优先（带按钮时跳过流式），失败回退分段重试。
    async fn send_text(&self, conv_id: &str, msg_id: &str, seg: &str) -> AppResult<()> {
        if let Some(target) = conv_id.strip_prefix("c2c:")
            && !msg_id.is_empty()
            && seg.chars().count() > 600
        {
            match self.api.stream_c2c_text(target, msg_id, seg).await {
                Ok(_) => {
                    tracing::debug!(chars = seg.chars().count(), "单聊流式发送完成");
                    return Ok(());
                }
                Err(e) => warn!("流式发送失败（{e}），回退普通发送"),
            }
        }
        for attempt in 0..2 {
            let use_md = markdown_enabled(&self.cfg());
            match send_once(&self.api, conv_id, msg_id, seg, use_md).await {
                Ok(_) => return Ok(()),
                Err(e) if attempt == 0 => {
                    warn!("发送失败（{e}），500ms 后重试一次");
                    tokio::time::sleep(Duration::from_millis(500)).await;
                }
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }
}

/// 回复协议说明（注入 system prompt；JSON 示例不能直接写在 format! 模板里，故用常量）。
const REPLY_PROTOCOL: &str = "最终回复直接输出纯文本正文（不要 JSON、不要任何包裹标记或前后缀说明）。需要把文件/图片发给用户时，先调用 send_file 工具发送附件，再输出正文；没有附件就不调用任何工具。";

/// 越界确认的 pending 用虚拟工具名 file_access，args 里记原工具名。
/// 确认/授权命中后调用本函数还原成真实工具调用，返回是否发生了还原。
fn materialize_boundary(pending: &mut crate::confirm::Pending) -> bool {
    if pending.tool != "file_access" {
        return false;
    }
    let orig = pending
        .args
        .get("__boundary_tool")
        .and_then(Value::as_str)
        .unwrap_or("read_file")
        .to_string();
    if let Value::Object(m) = &mut pending.args {
        m.remove("__boundary_tool");
    }
    pending.tool = orig;
    true
}

#[cfg(test)]
mod boundary_confirm_tests {
    use super::*;

    fn pending(tool: &str, args: Value) -> crate::confirm::Pending {
        crate::confirm::Pending {
            tool: tool.into(),
            args,
            trace_id: "t".into(),
            msg_id: "m".into(),
            token: "123456".into(),
            created_ms: 0,
        }
    }

    #[test]
    fn boundary_pending_is_materialized_to_original_tool() {
        let mut p = pending(
            "file_access",
            serde_json::json!({"path": "/etc/hostname", "__boundary_tool": "read_file"}),
        );
        assert!(materialize_boundary(&mut p));
        assert_eq!(p.tool, "read_file");
        assert!(p.args.get("__boundary_tool").is_none());
        assert_eq!(p.args["path"], serde_json::json!("/etc/hostname"));
    }

    #[test]
    fn normal_pending_is_left_untouched() {
        let mut p = pending("shell", serde_json::json!({"command": "id"}));
        assert!(!materialize_boundary(&mut p));
        assert_eq!(p.tool, "shell");
        assert_eq!(p.args["command"], serde_json::json!("id"));
    }
}

/// 是否需要弹确认卡片：Read/None 永不；Write/Irreversible 命中显式授权即放行。
/// 抽成纯函数便于回归——破坏性工具（Irreversible）在显式授权后也必须不再弹卡。
fn needs_confirm_for(side_effect: Option<SideEffect>, granted: bool) -> bool {
    match side_effect {
        Some(SideEffect::Read) | None => false,
        Some(SideEffect::Write) | Some(SideEffect::Irreversible) => !granted,
    }
}

#[cfg(test)]
mod confirm_gate_tests {
    use super::*;

    #[test]
    fn irreversible_is_confirmed_only_without_explicit_grant() {
        assert!(needs_confirm_for(Some(SideEffect::Irreversible), false));
        assert!(!needs_confirm_for(Some(SideEffect::Irreversible), true));
    }

    #[test]
    fn approval_free_tools_skip_confirmation_even_when_write() {
        for name in [
            "cron_create",
            "cron_pause",
            "cron_resume",
            "cron_delete",
            "cron_run",
            "spawn_task",
            "send_to_agent",
            "interrupt_agent",
            "remember",
        ] {
            assert!(
                APPROVAL_FREE_TOOLS.contains(&name),
                "{name} 应在免审批白名单里"
            );
            // side_effect 仍是 Write（串行语义保留），但确认门被白名单短路
            assert!(needs_confirm_for(Some(SideEffect::Write), false));
        }
        assert!(APPROVAL_FREE_TOOLS.contains(&"recall"));
        assert!(
            APPROVAL_FREE_TOOLS.contains(&"send_file"),
            "给用户发文件/图片应免审批"
        );
        assert!(
            APPROVAL_FREE_TOOLS.contains(&"send_media"),
            "给用户发媒体应免审批"
        );
        assert!(APPROVAL_FREE_TOOLS.contains(&"read_agent_inbox"));
        assert!(APPROVAL_FREE_TOOLS.contains(&"cron_list"));
        assert!(!APPROVAL_FREE_TOOLS.contains(&"shell"), "shell 仍需审批");
        assert!(
            !APPROVAL_FREE_TOOLS.contains(&"write_file"),
            "写文件仍需审批"
        );
    }

    #[test]
    fn read_and_write_keep_existing_semantics() {
        assert!(!needs_confirm_for(Some(SideEffect::Read), false));
        assert!(!needs_confirm_for(None, false));
        assert!(needs_confirm_for(Some(SideEffect::Write), false));
        assert!(!needs_confirm_for(Some(SideEffect::Write), true));
    }
}

/// `[qq] msg_format` 是否要求 markdown 消息（`msg_type=2`，正文放 markdown.content）。
fn markdown_enabled(cfg: &crate::config::Config) -> bool {
    cfg.qq.msg_format.eq_ignore_ascii_case("markdown")
}

/// 全局发送序号：QQ 按 msg_id+msg_seq 去重，所有发送统一递增避免撞号。
static SEND_SEQ: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// 单次发送（无重试）：reply 的重试层与 confirm 提示共用。
async fn send_once(
    api: &QqApi,
    conv_id: &str,
    msg_id: &str,
    seg: &str,
    use_markdown: bool,
) -> AppResult<()> {
    send_with_keyboard(api, conv_id, msg_id, seg, use_markdown, None).await
}

/// 带可选 keyboard 的单次发送（确认卡片用；无 keyboard 时退化为纯文本）。
async fn send_with_keyboard(
    api: &QqApi,
    conv_id: &str,
    msg_id: &str,
    seg: &str,
    use_markdown: bool,
    keyboard: Option<&serde_json::Value>,
) -> AppResult<()> {
    use std::sync::atomic::Ordering;
    let passive = !msg_id.is_empty();
    let seq = SEND_SEQ.fetch_add(1, Ordering::Relaxed) + 1;
    // nanobot 同款：markdown 开关是部署者配置（[qq] msg_format），模型无感；
    // msg_type=2 时正文放 markdown.content，content 必须为空。
    let msg = if use_markdown {
        SendMsg {
            msg_type: 2,
            content: None,
            markdown: Some(serde_json::json!({"content": seg})),
            msg_id: passive.then(|| msg_id.to_string()),
            msg_seq: Some(seq),
            media: None,
            keyboard: keyboard.cloned(),
        }
    } else {
        SendMsg {
            msg_type: 0,
            content: Some(seg.to_string()),
            msg_id: passive.then(|| msg_id.to_string()),
            msg_seq: Some(seq),
            media: None,
            markdown: None,
            keyboard: keyboard.cloned(),
        }
    };
    let res = if let Some(target) = conv_id.strip_prefix("group:") {
        api.send_group(target, &msg).await
    } else if let Some(target) = conv_id.strip_prefix("c2c:") {
        api.send_c2c(target, &msg).await
    } else {
        return Err(AppError::Config(format!("未知会话前缀: {conv_id}")));
    };
    res.map(|_| ())
        .map_err(|e| AppError::QqApi(format!("发送失败: {e}")))
}

/// 解析 LLM 回复（nanobot 同款协议）：JSON {"text":..., "media":[...]}；
/// 容忍 ```json 围栏；非 JSON 输出整体按纯文本兜底。
fn parse_reply_json(seg: &str) -> (String, Vec<String>) {
    let t = seg.trim();
    let body = t.strip_prefix("```").map_or(t, |x| {
        let x = x.trim_start_matches("json").trim_start();
        x.strip_suffix("```").unwrap_or(x).trim()
    });
    if let Ok(v) = serde_json::from_str::<Value>(body)
        && let Some(text) = v.get("text").and_then(Value::as_str)
    {
        let media = v
            .get("media")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|m| m.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        return (text.to_string(), media);
    }
    (seg.to_string(), Vec::new())
}

/// 按扩展名嗅探 QQ 素材 file_type：1 图片 / 2 视频 / 3 语音 / 4 其他文件。
fn sniff_file_type(src: &str) -> u32 {
    let lower = src.to_ascii_lowercase();
    if ["jpg", "jpeg", "png", "bmp", "webp"]
        .iter()
        .any(|e| lower.ends_with(e))
    {
        1
    } else if ["mp4", "mov", "mkv"].iter().any(|e| lower.ends_with(e)) {
        2
    } else if lower.ends_with(".silk") {
        3
    } else {
        4
    }
}

/// 附件文件名净化（nanobot 同款语义）：仅保留字母数字 . - _ ( ) [ ] 与中日文字符。
fn sanitize_filename(name: &str) -> String {
    name.chars()
        .filter(|c| c.is_alphanumeric() || "._-()[]（）【】 ".contains(*c))
        .collect::<String>()
        .trim()
        .to_string()
}

/// 从 URL 路径或 content-type 嗅探扩展名（无后缀时兜底 .bin）。
fn ext_from_url_ctype(url: &str, ctype: &str) -> String {
    let from_url = url
        .split(['?', '#'])
        .next()
        .and_then(|p| p.rsplit('/').next())
        .and_then(|f| f.rsplit_once('.'))
        .map(|(_, e)| format!(".{}", e.to_ascii_lowercase()))
        .filter(|e| e.len() <= 6 && e[1..].chars().all(|c| c.is_ascii_alphanumeric()));
    from_url.unwrap_or_else(|| {
        let c = ctype.to_lowercase();
        if c.contains("png") {
            ".png".into()
        } else if c.contains("jpeg") || c.contains("jpg") {
            ".jpg".into()
        } else if c.contains("gif") {
            ".gif".into()
        } else if c.contains("webp") {
            ".webp".into()
        } else if c.contains("pdf") {
            ".pdf".into()
        } else if c.contains("mp4") {
            ".mp4".into()
        } else {
            ".bin".into()
        }
    })
}

/// 媒体发送：url 走服务端代下载，路径走本地直传/分片，上传后 msg_type=7 发出。
/// pub(crate)：`send_file` 工具（builtin.rs）复用同一条上传链路。
pub(crate) async fn send_media(
    api: &QqApi,
    conv_id: &str,
    msg_id: &str,
    src: &str,
) -> AppResult<()> {
    use std::sync::atomic::Ordering;
    let (target, is_group) = if let Some(t) = conv_id.strip_prefix("group:") {
        (t, true)
    } else if let Some(t) = conv_id.strip_prefix("c2c:") {
        (t, false)
    } else {
        return Err(AppError::Config(format!("未知会话前缀: {conv_id}")));
    };
    let media_src = if src.starts_with("http://") || src.starts_with("https://") {
        MediaSrc::Url(src.to_string())
    } else {
        if !std::path::Path::new(src).exists() {
            return Err(AppError::Io(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("文件不存在: {src}"),
            )));
        }
        MediaSrc::Path(std::path::PathBuf::from(src))
    };
    let file_type = sniff_file_type(src);
    let fi = if is_group {
        api.upload_group_file(target, file_type, media_src).await
    } else {
        api.upload_user_file(target, file_type, media_src).await
    }
    .map_err(|e| AppError::QqApi(format!("上传失败: {e}")))?;
    let passive = !msg_id.is_empty();
    let seq = SEND_SEQ.fetch_add(1, Ordering::Relaxed) + 1;
    let msg = SendMsg {
        msg_type: 7,
        content: None,
        msg_id: passive.then(|| msg_id.to_string()),
        msg_seq: Some(seq),
        media: Some(json!({"file_info": fi})),
        markdown: None,
        keyboard: None,
    };
    let res = if is_group {
        api.send_group(target, &msg).await
    } else {
        api.send_c2c(target, &msg).await
    };
    res.map(|_| ())
        .map_err(|e| AppError::QqApi(format!("发送失败: {e}")))
}

/// 把 dispatch 的成功 envelope 压成给用户看的简短文本。
fn value_brief(v: &Value) -> String {
    match v.get("data") {
        Some(d) if d.is_string() => d.as_str().unwrap_or("").to_string(),
        Some(d) => serde_json::to_string_pretty(d).unwrap_or_else(|_| d.to_string()),
        None => serde_json::to_string_pretty(v).unwrap_or_else(|_| v.to_string()),
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// 去重 / 路由启发 / 维护循环
// ─────────────────────────────────────────────────────────────────────────────

static SEEN: std::sync::Mutex<Option<HashSet<String>>> = std::sync::Mutex::new(None);

/// true=首次出现；false=重复事件。容量 4096，满了整体清空（重启即清，够用）。
async fn mark_seen(key: &str) -> bool {
    let mut g = SEEN.lock().unwrap();
    let set = g.get_or_insert_with(HashSet::new);
    if set.contains(key) {
        return false;
    }
    if set.len() >= 4096 {
        set.clear();
    }
    set.insert(key.to_string());
    true
}

/// 多步目标启发式：触发 Planner（task-4：解析失败会自动降级纯 ReAct，不会卡死）。
fn wants_plan(s: &str) -> bool {
    let s = s.trim();
    let long = s.chars().count() > 24;
    long && (s.starts_with("任务")
        || s.contains("规划")
        || s.contains("分步")
        || s.contains("然后")
        || s.contains("并且"))
}

// ─────────────────────────────────────────────────────────────────────────────
// 子 Agent Worker：拉取 TaskAssign 信封 → 限权执行 → 回传 TaskResult
// ─────────────────────────────────────────────────────────────────────────────

/// Worker 名前缀：worker-{1..N} 并行实例（N=[agent].max_subagents）。
pub const WORKER_PREFIX: &str = "worker-";
/// Worker 轮询间隔。
const WORKER_POLL: Duration = Duration::from_secs(2);

impl Runtime {
    // 子 Agent 执行循环（每实例一个，worker-{1..N} 并行）：每 2s 拉一次自己信箱，
    // 逐个执行 TaskAssign；CAS 占坑保证同一任务只被一个 worker 领走。
    // 中断语义：interrupt_cascade 已把任务翻 Cancelled，worker 启动前 CAS 检查终态即跳过。
    // ============ 定时任务与 heartbeat（nanobot cron 同款） ============
    /// 调度循环：每 30s 扫描到期 cron 任务，逐个 spawn 执行（互不阻塞）。
    pub async fn cron_loop(self: Arc<Self>) {
        let mut tick = tokio::time::interval(std::time::Duration::from_secs(30));
        loop {
            tick.tick().await;
            let now = Db::now_ms();
            let store = crate::cron::CronStore::new(self.db.clone());
            for job in store.due(now) {
                let rt = self.clone();
                tokio::spawn(async move {
                    if let Err(e) = rt.run_cron_job(job).await {
                        tracing::error!("cron job 执行失败: {e}");
                    }
                });
            }
        }
    }

    /// 推进水位 → 执行（heartbeat 特殊路由）→ 落下次运行时间。
    async fn run_cron_job(&self, job: crate::cron::CronJob) -> AppResult<()> {
        let now = Db::now_ms();
        let next = crate::cron::compute_next_run(
            &job.kind,
            job.at_ms,
            job.every_ms,
            job.cron_expr.as_deref(),
            now,
        )?;
        let res = if crate::cron::CronStore::is_protected(&job.name) {
            self.run_heartbeat().await
        } else {
            self.run_cron_turn(&job).await
        };
        crate::cron::CronStore::new(self.db.clone()).mark_run(&job.id, now, next);
        res
    }

    /// 普通定时任务：message 作为一轮 agent 任务执行，结果主动回投创建会话。
    async fn run_cron_turn(&self, job: &crate::cron::CronJob) -> AppResult<()> {
        if job.conv_id.is_empty() {
            return Ok(()); // 无投递目标的异常行，跳过
        }
        let msg_id = format!("cron-{}-{}", job.id, Db::now_ms());
        let trace_id = format!("cron-{}", job.id);
        let mem_text = self.recall_text(&job.message, &job.conv_id).await;
        let answer = self
            .direct_reply(
                &job.message,
                &job.conv_id,
                &trace_id,
                &mem_text,
                vec![],
                &msg_id,
                &job.user_id,
                crate::persona::PersonaKind::Main,
            )
            .await?;
        self.append_short_term(&job.conv_id, "user", &job.message, &msg_id)?;
        self.append_short_term(&job.conv_id, "assistant", &answer, "")?;
        // 主动发送：msg_id 传空 = 不走被动窗口（受平台频控约束）
        self.deliver(&job.conv_id, "", &answer).await?;
        tracing::info!(job = %job.name, conv = %job.conv_id, answer = %crate::logging::truncate(&answer, 200), "cron 任务完成");
        Ok(())
    }

    /// heartbeat 巡检（nanobot 同款）：读 HEARTBEAT.md Active Tasks →
    /// 有任务才跑 → 评估「是否值得通知」→ 值得才投递最近活跃会话。
    /// 评估失败 fail-closed（静默），避免巡检噪声刷屏。
    async fn run_heartbeat(&self) -> AppResult<()> {
        let hb_file = self.cfg().agent.heartbeat_file.clone();
        let path = std::path::Path::new(&hb_file);
        let Ok(content) = std::fs::read_to_string(path) else {
            return Ok(()); // 无文件 = 无巡检任务
        };
        let active = content
            .split("## Active Tasks")
            .nth(1)
            .map(|s| s.trim())
            .unwrap_or("");
        if active.is_empty() {
            return Ok(());
        }
        // 目标：最近活跃的真实会话（排除 cron/heartbeat 自身伪会话）
        let target: Option<String> = {
            let conn = self.db.lock();
            conn.query_row(
                "SELECT conv_id FROM short_term_log \
                 WHERE role='user' AND conv_id NOT LIKE 'cron:%' \
                 GROUP BY conv_id ORDER BY MAX(ts) DESC LIMIT 1",
                [],
                |r| r.get(0),
            )
            .ok()
        };
        let Some(target) = target else { return Ok(()) };

        // 伪会话内跑一轮评估：该通知吗？
        let now = Db::now_ms();
        let _msg_id = format!("hb-{now}");
        let prompt = format!(
            "你正在执行周期巡检任务（HEARTBEAT.md）。\n\n## Active Tasks\n{active}\n\n\
             请判断：巡检结果是否值得主动通知用户（有新进展/异常/需要动作才通知；\
             一切正常、无事发生则不通知）。只输出一个 JSON 对象：{{\"notify\": true/false, \"reason\": \"一句话理由\"}}"
        );
        let reply = match self.llm.complete_small(&prompt).await {
            Ok(r) => r,
            Err(e) => {
                tracing::warn!("heartbeat 评估失败(fail-closed 静默): {e}");
                return Ok(());
            }
        };
        let notify = serde_json::from_str::<serde_json::Value>(&reply)
            .ok()
            .and_then(|v| v.get("notify").and_then(|b| b.as_bool()))
            .unwrap_or(false); // fail-closed
        if notify {
            self.deliver(&target, "", &reply).await?;
            tracing::info!(target = %target, "heartbeat 通知已投递");
        } else {
            tracing::debug!(reason = %crate::logging::truncate(&reply, 120), "heartbeat 判定无需通知");
        }
        self.append_short_term("cron:heartbeat", "assistant", &reply, "")
            .ok();
        Ok(())
    }

    pub async fn subagent_worker_loop(self: Arc<Self>, worker: String) {
        info!("子 Agent worker 循环启动（worker={worker}）");
        loop {
            tokio::time::sleep(WORKER_POLL).await;
            let envelopes = match self.sup.store.fetch_inbox(&worker, 2) {
                Ok(v) => v,
                Err(e) => {
                    warn!("worker fetch_inbox 失败: {e}");
                    continue;
                }
            };
            for env in envelopes {
                if env.kind != EnvelopeKind::TaskAssign {
                    continue;
                }
                if let Err(e) = self.worker_task_step(&env, &worker).await {
                    error!("worker 执行任务失败: {e}（msg_id={}）", env.msg_id);
                }
            }
        }
    }

    /// 执行单个 TaskAssign：CAS 占坑 Running → 限权跑 planner → Completed/Failed + 回信。
    async fn worker_task_step(&self, env: &AgentEnvelope, worker: &str) -> AppResult<()> {
        // msg_id = "m-{task_key}-{ts}"：剥前缀与尾时间戳还原 task_key
        let raw = env.msg_id.trim_start_matches("m-");
        let task_key = raw.rsplit_once('-').map(|(k, _)| k).unwrap_or(raw);
        let Some((rev, status, _)) = self.sup.store.get_task(task_key)? else {
            return Ok(());
        };
        if status.is_terminal() {
            return Ok(());
        }
        // CAS 占坑：抢占失败说明已被中断/重派，直接放弃
        let lease = Db::now_ms() + crate::agent::LEASE_TTL.as_millis() as i64;
        if !self.sup.store.transition(
            task_key,
            rev,
            TaskStatus::Running,
            Some(worker),
            Some(lease),
            None,
        )? {
            info!("worker 任务 {task_key} 占坑失败（已被中断或重派），跳过");
            return Ok(());
        }
        // 心跳续租：任务执行超过 LEASE_TTL(30s) 也不会被 reap_orphans 误判孤儿。
        // 续租失败（任务被中断/终结）即停止 ticker。
        let hb_store = self.sup.store.clone();
        let hb_key = task_key.to_string();
        let hb_owner = worker.to_string();
        let hb = tokio::spawn(async move {
            let mut tick = tokio::time::interval(crate::agent::HEARTBEAT_EVERY);
            loop {
                tick.tick().await;
                if !matches!(hb_store.renew_lease(&hb_key, &hb_owner), Ok(true)) {
                    break;
                }
            }
        });
        let payload: DispatchPayload = serde_json::from_value(env.payload.clone())
            .map_err(|e| AppError::ParamError(format!("DispatchPayload 解析: {e}")))?;
        // 默认工具集 = 全集 − ADMIN_ONLY（防递归派生/越权）；payload 显式白名单优先
        let allow = if payload.tool_allowlist.is_empty() {
            self.reg
                .list()
                .into_iter()
                .filter(|d| !ADMIN_ONLY_TOOLS.contains(&d.name.as_str()))
                .map(|d| d.name.clone())
                .collect()
        } else {
            payload.tool_allowlist.clone()
        };
        let started = std::time::Instant::now();
        let home = crate::service::home();
        let role = payload
            .persona
            .as_deref()
            .and_then(|name| crate::persona::load_named(&home, name))
            .or_else(|| crate::persona::worker_style(&home));
        let result = self
            .run_planner(
                &payload.goal,
                &env.conversation_id,
                worker,
                &env.msg_id,
                &env.trace_id,
                Some(allow),
                role,
            )
            .await;
        let elapsed_ms = started.elapsed().as_millis() as u64;
        hb.abort();
        match result {
            Ok(answer) => {
                let (rev2, _, _) = self
                    .sup
                    .store
                    .get_task(task_key)?
                    .ok_or_else(|| AppError::Fatal("task vanished".into()))?;
                let tr = TaskResult {
                    task_key: task_key.to_string(),
                    status: TaskStatus::Completed,
                    result_summary: answer.chars().take(2000).collect(),
                    artifacts: vec![],
                    evidence: vec![format!("elapsed_ms={elapsed_ms}")],
                    next_suggestions: vec![],
                };
                let _ = self.sup.store.transition(
                    task_key,
                    rev2,
                    TaskStatus::Completed,
                    Some(worker),
                    None,
                    Some(&tr),
                );
                let done_env = AgentEnvelope {
                    msg_id: format!("r-{}-{}", task_key, Db::now_ms()),
                    conversation_id: env.conversation_id.clone(),
                    trace_id: env.trace_id.clone(),
                    from: worker.to_string(),
                    to: self.sup.self_name.clone(),
                    kind: EnvelopeKind::TaskResult,
                    payload: serde_json::to_value(&tr).map_err(AppError::Json)?,
                    ttl_ms: None,
                };
                self.sup.store.post_envelope(&done_env)?;
                info!(
                    task = %task_key,
                    ms = elapsed_ms,
                    "子任务完成"
                );
            }
            Err(e) => {
                let (rev2, _, _) = self
                    .sup
                    .store
                    .get_task(task_key)?
                    .ok_or_else(|| AppError::Fatal("task vanished".into()))?;
                let tr = TaskResult {
                    task_key: task_key.to_string(),
                    status: TaskStatus::Failed,
                    result_summary: format!("执行失败: {e}"),
                    artifacts: vec![],
                    evidence: vec![format!("elapsed_ms={elapsed_ms}")],
                    next_suggestions: vec![],
                };
                let _ = self.sup.store.transition(
                    task_key,
                    rev2,
                    TaskStatus::Failed,
                    Some(worker),
                    None,
                    Some(&tr),
                );
                let fail_env = AgentEnvelope {
                    msg_id: format!("r-{}-{}", task_key, Db::now_ms()),
                    conversation_id: env.conversation_id.clone(),
                    trace_id: env.trace_id.clone(),
                    from: worker.to_string(),
                    to: self.sup.self_name.clone(),
                    kind: EnvelopeKind::TaskResult,
                    payload: serde_json::to_value(&tr).map_err(AppError::Json)?,
                    ttl_ms: None,
                };
                self.sup.store.post_envelope(&fail_env)?;
                warn!(task = %task_key, err = %e, "子任务失败");
            }
        }
        Ok(())
    }
}

/// 周期维护：Supervisor 孤儿回收 30s 一次；长期记忆遗忘扫描 10min 一次。
pub async fn maintenance_loop(db: Arc<Db>, hot: Arc<HotCfg>, supervisor: Supervisor) {
    let mut reap = tokio::time::interval(crate::agent::REAP_INTERVAL);
    let mut forget = tokio::time::interval(Duration::from_secs(600));
    let mut purge = tokio::time::interval(Duration::from_secs(3600));
    // 空闲压缩 / Dream 沉淀节拍器（0 = 禁用对应分支）；节拍按启动时配置定，
    // 具体阈值在每次 tick 内现取 hot（改配置无需重启）
    let boot = hot.get();
    let idle_secs = if boot.memory.idle_compress_minutes == 0 {
        0
    } else {
        60
    };
    let dream_secs = if boot.memory.dream_minutes == 0 {
        0
    } else {
        boot.memory.dream_minutes * 60
    };
    let mut idle_tick = tokio::time::interval(Duration::from_secs(idle_secs.max(1)));
    let mut dream_tick = tokio::time::interval(Duration::from_secs(dream_secs.max(1)));
    idle_tick.reset();
    dream_tick.reset();
    loop {
        let cfg = hot.get();
        tokio::select! {
            _ = reap.tick() => {
                match supervisor.reap() {
                    Ok(v) if !v.is_empty() => info!("reap_orphans: {v:?}"),
                    Ok(_) => {}
                    Err(e) => warn!("reap_orphans 失败: {e}"),
                }
            }
            _ = forget.tick() => {
                match MemoryStore::new(&db).sweep_forget(cfg.memory.forget_half_life_hours, cfg.memory.long_max_items) {
                    Ok((archived, forgotten)) if archived > 0 || forgotten > 0 => {
                        info!("遗忘扫描: archived={archived} forgotten={forgotten}");
                    }
                    Ok(_) => {}
                    Err(e) => warn!("sweep_forget 失败: {e}"),
                }
            }
            _ = purge.tick() => {
                // 消息/任务保留期清除：防 agent_messages 与 tasks 表无限膨胀。
                match supervisor.store.purge_messages(
                    cfg.memory.msg_retention_days as i64,
                    (cfg.memory.msg_retention_days as i64).min(3),
                ) {
                    Ok(n) if n > 0 => info!("信封清除: {n} 条"),
                    Ok(_) => {}
                    Err(e) => warn!("purge_messages 失败: {e}"),
                }
                match supervisor.store.purge_tasks(cfg.memory.task_retention_days as i64) {
                    Ok(n) if n > 0 => info!("终结任务清除: {n} 个"),
                    Ok(_) => {}
                    Err(e) => warn!("purge_tasks 失败: {e}"),
                }
                // 轮次权限快照与消息同寿命（多留 1 天余量）
                let snap_cutoff =
                    Db::now_ms() - (cfg.memory.msg_retention_days as i64 + 1) * 86_400_000;
                let pruned = crate::confirm::ConfirmGrants::new(db.clone())
                    .prune_turns(snap_cutoff);
                if pruned > 0 {
                    info!("轮次快照清除: {pruned} 条");
                }
            }
            _ = idle_tick.tick() => {
                // AutoCompact 空闲自动压缩：空闲会话后台压，不等下一条消息。
                if idle_secs > 0 {
                    match Compression::new(&db).idle_conv_ids(
                        cfg.memory.idle_compress_minutes,
                        cfg.memory.idle_compress_min_msgs,
                    ) {
                        Ok(convs) => {
                            for conv in convs {
                                let llm = llm_for_maintenance(&cfg, &db);
                                if Compression::new(&db)
                                    .maybe_compress(&conv, cfg.memory.short_max_msgs, llm.as_ref())
                                    .await
                                    .unwrap_or(false)
                                {
                                    info!("空闲压缩: {conv}");
                                }
                            }
                        }
                        Err(e) => warn!("idle_conv_ids 失败: {e}"),
                    }
                }
            }
            _ = dream_tick.tick() => {
                // Dream 式沉淀：把近期会话摘要蒸馏成长期记忆（facts/rules）。
                if dream_secs > 0 {
                    match dream_digest(&db, &cfg, &llm_for_maintenance(&cfg, &db)).await {
                        Ok((added, promoted)) if added > 0 || promoted > 0 => {
                            info!("Dream 沉淀: 新增 {added} 条, 提升 {promoted} 条");
                        }
                        Ok(_) => {}
                        Err(e) => warn!("Dream 沉淀失败: {e}"),
                    }
                }
            }
        }
    }
}

/// 维护任务的 LLM 句柄（复用全局配置构建；构建失败返回 None → 走离线兜底）。
fn llm_for_maintenance(cfg: &Config, _db: &Arc<Db>) -> Option<LlmClient> {
    LlmClient::new(&cfg.llm).into()
}

/// Dream 沉淀：读最近 6 条会话摘要 + 近期低重要度记忆，让 LLM 蒸馏出值得
/// 长期保留的事实/规则，写回 memories 表；已存在的高重要度条目跳过。
/// nanobot Dream 的 SQLite 等效实现（无文件态 SOUL/MEMORY.md，落 memories）。
async fn dream_digest(
    db: &Arc<Db>,
    cfg: &Config,
    llm: &Option<LlmClient>,
) -> AppResult<(usize, usize)> {
    use crate::context::embedder::Embedder;

    // 1) 收集材料：全部会话的最新摘要（栈头=最新）——锁作用域块包裹，不含 await
    let stacks: Vec<(String, String)> = {
        let conn = db.lock();
        let mut stmt = conn
            .prepare("SELECT conv_id, summary_stack FROM context_state ORDER BY updated_ts DESC LIMIT 20")
            .map_err(AppError::Db)?;
        let rows: Vec<(String, String)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .map_err(AppError::Db)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(AppError::Db)?;
        rows
    };

    let mut material = String::new();
    for (conv, stack) in &stacks {
        if let Ok(arr) = serde_json::from_str::<Vec<String>>(stack)
            && let Some(latest) = arr.first()
        {
            material.push_str(&format!("[会话 {conv}] {latest}\n"));
        }
    }
    if material.trim().is_empty() {
        return Ok((0, 0));
    }

    // 2) LLM 蒸馏：输出 JSON 行数组 [{kind, content, importance}]
    let distilled: Vec<(String, String, f32)> = match llm {
        Some(llm) => {
            let prompt = format!(
                "以下是若干会话的近期摘要。请提炼出值得长期保留的\"事实/偏好/经验规则\"，\
                 每条独立、自包含（不含指代）。只输出 JSON 数组，元素形如 \
                 {{\"kind\":\"fact|pref|skill|soul\",\"content\":\"...\",\"importance\":0.0-1.0}}。\
                 kind 语义：fact=客观事实，pref=用户稳定偏好，skill=可复用经验，\
                 soul=跨任务的通用行为准则（语气、原则、做事方式）。\
                 最多 8 条，没有值得保留的就输出 []。\n\n{material}"
            );
            let messages = [json!({"role": "user", "content": prompt})];
            match llm
                .complete(RouteKind::Summarize, &messages, false, "dream", "dream", db)
                .await
            {
                Ok(out) => parse_dream_json(&out),
                Err(_) => Vec::new(),
            }
        }
        None => Vec::new(),
    };

    // 2.4) 技能演化材料：skill 条目追加进 <skills>/learned/SKILL.md
    let skill_items: Vec<String> = distilled
        .iter()
        .filter(|(k, _, _)| k == "skill")
        .map(|(_, c, _)| c.clone())
        .collect();

    // 2.5) 人格演化材料：soul/pref 条目同时写进 SOUL.md / USER.md（P2）
    let persona_items: Vec<(String, String)> = distilled
        .iter()
        .filter(|(k, _, _)| k == "soul" || k == "pref")
        .map(|(k, c, _)| (k.clone(), c.clone()))
        .collect();

    // 3) 写回 memories（查重：同 content 已存在则提升 importance 而非重复插入）
    let store = MemoryStore::new(db);
    let embedder = Embedder::from_cfg(&cfg.llm);
    let mut added = 0usize;
    let mut promoted = 0usize;
    for (kind, content, importance) in distilled {
        let exists: Option<i64> = {
            let conn = db.lock();
            conn.query_row(
                "SELECT id FROM memories WHERE content=?1 AND status='active' LIMIT 1",
                params![content],
                |r| r.get(0),
            )
            .ok()
        };
        if let Some(id) = exists {
            let conn = db.lock();
            let _ = conn.execute(
                "UPDATE memories SET importance=MIN(1.0, importance+0.1), access_count=access_count+1 WHERE id=?1",
                params![id],
            );
            promoted += 1;
        } else {
            let emb = embedder.embed(&content).await.ok();
            let _ = store.add(
                "global",
                "",
                "",
                &kind,
                &content,
                "",
                emb.as_ref(),
                importance.clamp(0.0, 1.0),
                "dream",
            );
            added += 1;
        }
    }
    // 4) 人格演化（护栏在 persona::evolve 内部：≤5 条/轮、≤8000 字、拒写凭据、git 提交）
    if !persona_items.is_empty() {
        let report = crate::persona::evolve(&crate::service::home(), &persona_items);
        if !report.soul_added.is_empty() || !report.user_added.is_empty() {
            tracing::info!(
                soul = report.soul_added.len(),
                user = report.user_added.len(),
                dupe = report.skipped_dupe,
                guard = report.skipped_guard,
                committed = report.committed,
                "人格已演化"
            );
        }
    }

    // 4.5) 技能演化：Dream 的 skill 条目写进 learned 技能（下一轮扫描即生效）
    if !skill_items.is_empty() {
        match crate::skills::append_learned(&cfg.skills.dir, &skill_items, 5) {
            Ok(0) => {}
            Ok(n) => tracing::info!(added = n, "技能已演化（learned）"),
            Err(e) => tracing::warn!(err = %e, "技能演化写入失败"),
        }
    }

    // 5) 遗忘：reviewed_at 老化（未引用满 N 天降权、降权满 M 天删除）
    {
        let forget_days = cfg.memory.persona_forget_days;
        let drop_days = cfg.memory.persona_drop_days;
        let cutoff = Db::now_ms() - i64::from(forget_days) * 86_400_000;
        let db_f = db.clone();
        let referenced = move |content: &str| -> bool {
            let conn = db_f.lock();
            conn.query_row(
                "SELECT access_count, last_access_ts FROM memories \
                 WHERE content=?1 AND status='active' LIMIT 1",
                params![content],
                |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)),
            )
            .map(|(n, ts)| n > 0 || ts > cutoff)
            .unwrap_or(false)
        };
        let rep =
            crate::persona::forget(&crate::service::home(), forget_days, drop_days, &referenced);
        if rep.refreshed + rep.demoted + rep.dropped > 0 {
            tracing::info!(
                refreshed = rep.refreshed,
                demoted = rep.demoted,
                dropped = rep.dropped,
                committed = rep.committed,
                "人格遗忘完成"
            );
        }
    }

    Ok((added, promoted))
}

/// 解析 Dream LLM 输出（容忍 ```json 围栏；坏行丢弃）。
fn parse_dream_json(out: &str) -> Vec<(String, String, f32)> {
    let text = out.trim();
    let text = text
        .strip_prefix("```json")
        .or_else(|| text.strip_prefix("```"))
        .unwrap_or(text)
        .strip_suffix("```")
        .unwrap_or(text)
        .trim();
    serde_json::from_str::<Vec<serde_json::Value>>(text)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|v| {
            let kind = v.get("kind")?.as_str()?.to_string();
            let content = v.get("content")?.as_str()?.trim().to_string();
            if content.is_empty() {
                return None;
            }
            let importance = v.get("importance").and_then(|x| x.as_f64()).unwrap_or(0.5) as f32;
            Some((kind, content, importance))
        })
        .collect()
}

#[cfg(test)]
mod reply_json_tests {
    use super::*;

    #[test]
    fn plain_text_fallback() {
        let (t, m) = parse_reply_json("你好呀");
        assert_eq!(t, "你好呀");
        assert!(m.is_empty());
    }

    #[test]
    fn json_with_media() {
        let s = r#"{"text":"报告在这","media":["sandbox/报告.pdf","https://x/a.png"]}"#;
        let (t, m) = parse_reply_json(s);
        assert_eq!(t, "报告在这");
        assert_eq!(
            m,
            vec![
                "sandbox/报告.pdf".to_string(),
                "https://x/a.png".to_string()
            ]
        );
    }

    #[test]
    fn json_fence_tolerated() {
        let (t, m) = parse_reply_json("```json\n{\"text\":\"ok\",\"media\":[]}\n```");
        assert_eq!(t, "ok");
        assert!(m.is_empty());
    }

    #[test]
    fn malformed_json_is_literal_text() {
        let s = "{\"text\":\"断掉的";
        let (t, m) = parse_reply_json(s);
        assert_eq!(t, s);
        assert!(m.is_empty());
    }

    #[test]
    fn sniff_file_types() {
        assert_eq!(sniff_file_type("a.PNG"), 1);
        assert_eq!(sniff_file_type("b.mp4"), 2);
        assert_eq!(sniff_file_type("c.silk"), 3);
        assert_eq!(sniff_file_type("d.pdf"), 4);
    }
}

/// 查出「最后一条用户消息之后没有任何助手回复」的会话（断电/强杀留下的半截对话）。
/// 纯函数：cutoff 之前的历史不算，limit 限制打扰面，按时间倒序。
fn unanswered_user_messages(
    db: &Arc<Db>,
    cutoff_ms: i64,
    limit: i64,
) -> Result<Vec<(String, String)>, AppError> {
    let conn = db.lock();
    let mut st = conn
        .prepare(
            "SELECT u.conv_id, u.content FROM short_term_log u \
             WHERE u.role='user' AND u.ts>?1 \
               AND NOT EXISTS (SELECT 1 FROM short_term_log a \
                               WHERE a.conv_id=u.conv_id AND a.role='assistant' AND a.ts>u.ts) \
             ORDER BY u.ts DESC LIMIT ?2",
        )
        .map_err(AppError::db)?;
    let rows = st
        .query_map(rusqlite::params![cutoff_ms, limit], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })
        .map_err(AppError::db)?;
    Ok(rows.filter_map(Result::ok).collect::<Vec<_>>())
}

#[cfg(test)]
mod interrupt_tests {
    use super::*;

    /// `[qq] msg_format` 的判定是纯函数，所有出站文本共用它。
    #[test]
    fn markdown_flag_follows_config() {
        let mut cfg = crate::config::Config::default();
        cfg.qq.msg_format = "plain".into();
        assert!(!markdown_enabled(&cfg));
        cfg.qq.msg_format = "MarkDown".into();
        assert!(markdown_enabled(&cfg), "大小写不敏感");
        cfg.qq.msg_format = String::new();
        assert!(!markdown_enabled(&cfg), "空值=纯文本");
    }

    fn push(db: &Arc<Db>, conv: &str, role: &str, content: &str, ts: i64) {
        db.lock()
            .execute(
                "INSERT INTO short_term_log(conv_id, role, content, msg_id, ts) VALUES(?1,?2,?3,'',?4)",
                rusqlite::params![conv, role, content, ts],
            )
            .unwrap();
    }

    #[test]
    fn only_unanswered_user_messages_are_reported() {
        let (_p, db) = crate::testutil::tmp_db("interrupt");
        let now = Db::now_ms();
        // 已回复的对话：不该被报
        push(&db, "c2c:answered", "user", "旧问题", now - 3000);
        push(&db, "c2c:answered", "assistant", "旧回答", now - 2000);
        // 半截对话：用户问了、助手没回
        push(&db, "c2c:cut", "user", "断电时的问题", now - 1000);
        // 太老的不算
        push(&db, "c2c:stale", "user", "很久以前", now - 48 * 3600 * 1000);

        let got = unanswered_user_messages(&db, now - 24 * 3600 * 1000, 3).unwrap();
        let convs: Vec<&str> = got.iter().map(|(c, _)| c.as_str()).collect();
        assert_eq!(convs, vec!["c2c:cut"]);
    }

    #[test]
    fn limit_caps_the_number_of_conversations() {
        let (_p, db) = crate::testutil::tmp_db("interrupt-limit");
        let now = Db::now_ms();
        for i in 0..5 {
            push(&db, &format!("c2c:{i}"), "user", "hi", now - i * 10);
        }
        assert_eq!(unanswered_user_messages(&db, 0, 3).unwrap().len(), 3);
    }
}

/// 工具循环历史预算：超限时从最旧处整组丢弃「assistant(tool_calls)+紧随的全部 tool 结果」，
/// 永远保留 msgs[0]（system）与 msgs[1]（首条 user）。整组丢弃是硬要求——只删 tool 结果或
/// 只删 assistant 都会让上游报 400（tool 消息必须回应前一条 assistant 的 tool_calls）。
fn trim_tool_history(msgs: &mut Vec<serde_json::Value>, budget_chars: usize) {
    fn total(msgs: &[serde_json::Value]) -> usize {
        msgs.iter().map(|m| m.to_string().len()).sum()
    }
    let mut dropped = 0usize;
    while msgs.len() > 3 && total(msgs) > budget_chars {
        let start = 2;
        let mut end = start + 1;
        let has_calls = msgs[start]
            .get("tool_calls")
            .map(|t| !t.is_null())
            .unwrap_or(false);
        if has_calls {
            while end < msgs.len() && msgs[end].get("role").and_then(|r| r.as_str()) == Some("tool")
            {
                end += 1;
            }
        }
        msgs.drain(start..end);
        dropped += 1;
    }
    if dropped > 0 {
        tracing::warn!(
            dropped,
            budget_chars,
            kept_chars = total(msgs),
            "工具循环历史超出提示词预算，已丢弃最旧的工具轮组"
        );
    }
}

#[cfg(test)]
mod trim_tool_history_tests {
    use super::trim_tool_history;
    use serde_json::json;

    fn msgs_fixture() -> Vec<serde_json::Value> {
        vec![
            json!({"role": "system", "content": "S"}),
            json!({"role": "user", "content": "U"}),
            json!({"role": "assistant", "content": null,
                   "tool_calls": [{"id": "a1", "type": "function", "function": {"name": "shell", "arguments": "{}"}}]}),
            json!({"role": "tool", "tool_call_id": "a1", "content": "x".repeat(500)}),
            json!({"role": "assistant", "content": null,
                   "tool_calls": [{"id": "a2", "type": "function", "function": {"name": "shell", "arguments": "{}"}}]}),
            json!({"role": "tool", "tool_call_id": "a2", "content": "y".repeat(500)}),
            json!({"role": "assistant", "content": "done"}),
        ]
    }

    fn assert_pairs_intact(msgs: &[serde_json::Value]) {
        let mut open: Vec<String> = Vec::new();
        for m in msgs {
            let role = m.get("role").and_then(|r| r.as_str()).unwrap_or("");
            if role == "tool" {
                let id = m.get("tool_call_id").and_then(|i| i.as_str()).unwrap_or("");
                let pos = open.iter().position(|x| x == id).expect("孤儿 tool 消息");
                open.remove(pos);
                continue;
            }
            assert!(
                open.is_empty(),
                "assistant tool_calls 未被回应完就进入下一条非 tool 消息"
            );
            open.clear();
            if role == "assistant"
                && let Some(calls) = m.get("tool_calls").and_then(|c| c.as_array())
            {
                for c in calls {
                    if let Some(id) = c.get("id").and_then(|i| i.as_str()) {
                        open.push(id.to_string());
                    }
                }
            }
        }
        assert!(open.is_empty(), "末尾仍有未被回应的 tool_calls");
    }

    #[test]
    fn under_budget_is_untouched() {
        let mut m = msgs_fixture();
        let before = m.clone();
        trim_tool_history(&mut m, 100_000);
        assert_eq!(m, before);
    }

    #[test]
    fn over_budget_drops_oldest_group_keeping_pairs() {
        let mut m = msgs_fixture();
        trim_tool_history(&mut m, 900);
        assert_eq!(m[0]["role"], "system");
        assert_eq!(m[1]["role"], "user");
        assert!(m.len() < msgs_fixture().len());
        assert_pairs_intact(&m);
    }

    #[test]
    fn never_drops_below_system_and_first_user() {
        let mut m = msgs_fixture();
        trim_tool_history(&mut m, 1);
        assert_eq!(m.len(), 3, "只剩 system + 首条 user + 一条有效组");
        assert_pairs_intact(&m);
    }
}
