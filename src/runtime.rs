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

use crate::agent::Supervisor;
use crate::config::Config;
use crate::context::budget::estimate_tokens;
use crate::context::compress::Compression;
use crate::context::embedder::Embedder;
use crate::context::store::MemoryStore;
use crate::error::{AppError, AppResult};
use crate::guard::Verdict;
use crate::llm::client::{LlmClient, RouteKind};
use crate::planner::{LlmBridge, Planner, TerminationReason, ToolCtx, ToolExecutor};
use crate::qq::api::{QqApi, SendMsg};
use crate::qq::gateway::QqEvent;
use crate::skills;
use crate::store::db::Db;
use crate::tools;
use crate::tools::registry::Registry;

const WINDOW_TOKEN_BUDGET: usize = 4000;

// ─────────────────────────────────────────────────────────────────────────────
// planner 适配层：ToolExecutor / LlmBridge
// ─────────────────────────────────────────────────────────────────────────────

struct RuntimeExecutor {
    reg: Arc<Registry>,
    db: Arc<Db>,
    cfg: Arc<Config>,
}

/// 仅管理员可用的工具：非 admin 用户（不在 guard.admin_openids）的
/// allowlist 会被剔除这些工具，从 guard 白名单层硬拒。
const ADMIN_ONLY_TOOLS: &[&str] = &["shell"];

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
            let args: Value = serde_json::from_str(&args_json)
                .map_err(|e| AppError::ParamError(format!("args json: {e}")))?;
            let trace_id = format!("{}-{}", ctx.session_id, ctx.msg_id);
            // 角色 → allowlist：admin（扫码绑定的 user_openid 或配置白名单）拿全集；
            // 其他用户剔除 ADMIN_ONLY_TOOLS。空 override = 全集（registry 语义）。
            let is_admin = !self.cfg.guard.admin_openids.is_empty()
                && self
                    .cfg
                    .guard
                    .admin_openids
                    .iter()
                    .any(|a| a == &ctx.user_openid);
            let allow: Vec<String> = if is_admin {
                Vec::new()
            } else {
                self.reg
                    .list()
                    .into_iter()
                    .filter(|d| !ADMIN_ONLY_TOOLS.contains(&d.name.as_str()))
                    .map(|d| d.name.clone())
                    .collect()
            };
            let v = self
                .reg
                .dispatch(
                    &tool,
                    args,
                    "main",
                    &trace_id,
                    Some(&ctx.msg_id),
                    &self.cfg,
                    &self.db,
                    &allow,
                    None,
                )
                .await?;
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
    pub cfg: Arc<Config>,
    pub db: Arc<Db>,
    pub api: Arc<QqApi>,
    pub reg: Arc<Registry>,
    pub llm: Arc<LlmClient>,
    embedder: Arc<Embedder>,
    skills: skills::SharedSkills,
}

impl Runtime {
    /// 装配：LLM 客户端、防护、内置五件套、MCP 池接入。
    pub async fn new(cfg: Config, db: Arc<Db>, api: Arc<QqApi>) -> AppResult<Arc<Self>> {
        let cfg = Arc::new(cfg);
        let llm = Arc::new(LlmClient::new(&cfg.llm));
        let embedder = Arc::new(Embedder::from_cfg(&cfg.llm));

        let mut reg = Registry::new(&cfg.guard);
        // 内置工具 + MCP 接入集中在 tools::builtin（新增工具只改那里）
        tools::builtin::register_all(
            &mut reg,
            &tools::builtin::BuiltinDeps {
                db: db.clone(),
                embedder: embedder.clone(),
                cfg: cfg.clone(),
            },
        )
        .await?;

        Ok(Arc::new(Self {
            cfg,
            db,
            api,
            reg: Arc::new(reg),
            llm,
            embedder,
            skills: Arc::new(skills::SkillSet::load_dir(&skills::skills_dir())),
        }))
    }

    /// 单事件入口（main 侧并发控制在 EVENT_CONCURRENCY）。
    pub async fn handle_event(&self, ev: QqEvent) {
        if let Err(e) = self.handle_event_inner(&ev).await {
            error!("事件处理失败: {e}（event={}）", ev.id);
        }
    }

    async fn handle_event_inner(&self, ev: &QqEvent) -> AppResult<()> {
        // 1) 只处理群 AT / C2C 事件，解析会话键
        let (conv_id, user_openid) = match ev.t.as_str() {
            "GROUP_AT_MESSAGE_CREATE" => {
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
        let content = content.trim().to_string();
        if content.is_empty() {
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
        let trace_id = format!("{conv_id}-{msg_id}");
        let t0 = std::time::Instant::now();
        tracing::info!(
            event = %ev.id, t = %ev.t, conv = %conv_id, user = %user_openid, msg_id = %msg_id,
            content = %crate::logging::truncate(&content, 200),
            "收到消息"
        );

        // 4) 防护闸 P0：限频
        if matches!(
            self.reg
                .guard
                .check_rate(&user_openid, self.cfg.guard.rate_limit_per_min),
            Verdict::Deny
        ) {
            warn!("限频命中 user={user_openid}，静默丢弃");
            return Ok(()); // 静默，避免回复风暴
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

        // 6) 短期记忆：原文落库 + 触发压缩
        self.append_short_term(&conv_id, "user", &content, &msg_id)?;
        let _ = Compression::new(&self.db)
            .maybe_compress(&conv_id, self.cfg.memory.short_max_msgs, Some(&self.llm))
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
            self.run_planner(&content, &conv_id, &user_openid, &msg_id, &trace_id)
                .await?
        } else {
            self.direct_reply(&content, &conv_id, &trace_id, &mem_text)
                .await?
        };

        // 9) 分段发送 + assistant 原文落库
        let segs = LlmClient::split_reply(&answer);
        for (i, seg) in segs.iter().enumerate() {
            tracing::debug!(conv = %conv_id, trace_id = %trace_id, seg = i + 1, total = segs.len(), chars = seg.chars().count(), "发送分段");
            self.reply(&conv_id, &msg_id, seg).await?;
            self.append_short_term(&conv_id, "assistant", seg, "")?;
        }
        tracing::info!(
            conv = %conv_id, trace_id = %trace_id, segs = segs.len(),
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

    async fn direct_reply(
        &self,
        content: &str,
        conv_id: &str,
        trace_id: &str,
        mem_text: &str,
    ) -> AppResult<String> {
        let window = Compression::new(&self.db)
            .window_segment(conv_id, WINDOW_TOKEN_BUDGET)
            .unwrap_or_default();
        let window_text = window.join("\n");
        let skill_text = self
            .skills
            .match_skill(content)
            .map(|s| format!("<skill name=\"{}\">\n{}\n</skill>", s.name, s.instructions))
            .unwrap_or_default();
        if !skill_text.is_empty() {
            tracing::debug!(conv = %conv_id, trace_id = %trace_id, "技能命中注入");
        }
        let kind =
            if content.chars().count() <= 12 && !content.contains('？') && !content.contains('?') {
                RouteKind::Chitchat
            } else {
                RouteKind::Qa
            };
        let prompt = format!(
            "你是 minibot，一个跑在 QQ 上的助手。回答简洁、口语化、直接给结论；\
             <memory> 与 <recent> 是内部上下文，不要复述标签本身。\
             <skill> 命中时严格按其中的步骤执行。\n\n\
             {}\
             <memory>\n{mem_text}\n</memory>\n\n\
             <recent>\n{window_text}\n</recent>\n\n\
             用户消息：{content}",
            if skill_text.is_empty() {
                String::new()
            } else {
                format!("{skill_text}\n\n")
            }
        );
        let msgs = vec![json!({"role": "user", "content": prompt})];
        self.llm
            .complete(kind, &msgs, false, conv_id, trace_id, &self.db)
            .await
    }

    async fn run_planner(
        &self,
        goal: &str,
        conv_id: &str,
        user_openid: &str,
        msg_id: &str,
        trace_id: &str,
    ) -> AppResult<String> {
        let exec = Arc::new(RuntimeExecutor {
            reg: self.reg.clone(),
            db: self.db.clone(),
            cfg: self.cfg.clone(),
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
        // 技能命中：把指令包注入目标（规划任务同样支持 skill）
        let goal_owned = match self.skills.match_skill(goal) {
            Some(s) => {
                tracing::debug!(conv = %conv_id, trace_id = %trace_id, skill = %s.name, "规划任务技能命中");
                format!(
                    "【技能 {} 要求】\n{}\n\n【任务目标】\n{goal}",
                    s.name, s.instructions
                )
            }
            None => goal.to_string(),
        };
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

    /// 发送回复：group:/c2c: 前缀路由；带 msg_id+msg_seq 走被动 5min 窗口，失败重试一次。
    async fn reply(&self, conv_id: &str, msg_id: &str, seg: &str) -> AppResult<()> {
        let passive = !msg_id.is_empty();
        for attempt in 0..2 {
            let res = if let Some(target) = conv_id.strip_prefix("group:") {
                self.api
                    .send_group(
                        target,
                        &SendMsg {
                            msg_type: 0,
                            content: Some(seg.to_string()),
                            msg_id: passive.then(|| msg_id.to_string()),
                            msg_seq: Some((attempt as u32) + 1),
                            media: None,
                        },
                    )
                    .await
            } else if let Some(target) = conv_id.strip_prefix("c2c:") {
                self.api
                    .send_c2c(
                        target,
                        &SendMsg {
                            msg_type: 0,
                            content: Some(seg.to_string()),
                            msg_id: passive.then(|| msg_id.to_string()),
                            msg_seq: Some((attempt as u32) + 1),
                            media: None,
                        },
                    )
                    .await
            } else {
                return Err(AppError::Config(format!("未知会话前缀: {conv_id}")));
            };
            match res {
                Ok(_) => return Ok(()),
                Err(e) if attempt == 0 => {
                    warn!("发送失败（{e}），500ms 后重试一次");
                    tokio::time::sleep(Duration::from_millis(500)).await;
                }
                Err(e) => return Err(AppError::QqApi(format!("发送失败: {e}"))),
            }
        }
        Ok(())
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

/// 周期维护：Supervisor 孤儿回收 30s 一次；长期记忆遗忘扫描 10min 一次。
pub async fn maintenance_loop(db: Arc<Db>, cfg: Arc<Config>, supervisor: Supervisor) {
    let mut reap = tokio::time::interval(crate::agent::REAP_INTERVAL);
    let mut forget = tokio::time::interval(Duration::from_secs(600));
    loop {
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
        }
    }
}
