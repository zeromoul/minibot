//! planner 视角的 LLM 桥：`LlmBridge` trait + Runtime 侧适配器 `RuntimeLlm`。
//!
//! 放在 llm 模块内是因为它只依赖 LLM 客户端与 Db，不依赖 Runtime。

use std::sync::Arc;

use serde_json::json;

use crate::context::budget::estimate_tokens;
use crate::error::{AppError, AppResult};
use crate::llm::client::{LlmClient, RouteKind};
use crate::store::db::Db;
/// planner 视角的 LLM 口：complete(kind, prompt) -> (text, tokens_used)。
pub trait LlmBridge: Send + Sync {
    #[allow(clippy::type_complexity)] // trait 方法签名即 BoxFuture 形态
    fn complete(
        &self,
        kind: &str,
        prompt: &str,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<(String, u64), AppError>> + Send + '_>,
    >;
}

pub struct RuntimeLlm {
    pub(crate) llm: Arc<LlmClient>,
    pub(crate) db: Arc<Db>,
    pub(crate) conv_id: String,
    pub(crate) trace_id: String,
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
