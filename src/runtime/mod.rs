//! 运行时装配（task-1 架构定案的最小实现版）：
//! QQ 网关事件 → 去重 → 防护三道闸 → 短期记忆落库/压缩 → 长期记忆检索 →
//! LLM 直答 / Planner（Plan-and-Execute + ReAct）→ 内置工具 + MCP 工具 → 分段回复。
//!
//! 并发模型：main 侧 `Semaphore(8)` 限并发 per-event task；Db 单写者由
//! `Db::lock()`（std Mutex + WAL busy_timeout 5s）保证；周期任务（孤儿回收 /
//! 遗忘扫描）走 `maintenance_loop`。

use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use tracing::{error, info, warn};

use crate::agent::{
    AgentEnvelope, DispatchPayload, EnvelopeKind, Supervisor, TaskResult, TaskStatus,
};
use crate::config::Config;
use crate::confirm::{ConfirmGrants, PendingConfirms};
use crate::context::compress::Compression;
use crate::context::embedder::Embedder;
use crate::context::store::MemoryStore;
use crate::error::{AppError, AppResult};
use crate::guard::Verdict;
use crate::hotcfg::HotCfg;
use crate::llm::bridge::RuntimeLlm;
use crate::llm::client::{LlmClient, RouteKind};
use crate::llm::prompts::BUDGET_EXHAUSTED_FINALIZE_PROMPT;
use crate::planner::{Planner, TerminationReason, ToolCtx, ToolExecutor};
use crate::qq::api::QqApi;
use crate::qq::gateway::QqEvent;
use crate::store::db::Db;
use crate::tools;
use crate::tools::registry::{Registry, SideEffect};

const WINDOW_TOKEN_BUDGET: usize = 4000;

/// `grant session <工具|前缀>` 的默认有效期：1 小时（过期自动失效，无需 revoke）。
const SESSION_GRANT_TTL_MS: i64 = 60 * 60 * 1000;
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

mod core;
mod cron;
mod executor;
mod inbound;
mod reply;
mod turn;
mod worker;

pub use self::core::Runtime;
use self::executor::RuntimeExecutor;

/// 回复协议说明（注入 system prompt；JSON 示例不能直接写在 format! 模板里，故用常量）。
const REPLY_PROTOCOL: &str = "最终回复直接输出纯文本正文（不要 JSON、不要任何包裹标记或前后缀说明）。需要把文件/图片发给用户时，先调用 send_file 工具发送附件，再输出正文；没有附件就不调用任何工具。";

/// Worker 名前缀：worker-{1..N} 并行实例（N=[agent].max_subagents）。
pub const WORKER_PREFIX: &str = "worker-";
/// Worker 轮询间隔。
const WORKER_POLL: Duration = Duration::from_secs(2);
