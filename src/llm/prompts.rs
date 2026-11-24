//! LLM 提示词常量（与 runtime 解耦，便于单独审阅与复用）。

/// 直答工具预算耗尽时的收尾提示（nanobot `BUDGET_EXHAUSTED_FINALIZATION_PROMPT` 同款）。
/// 关键：这次请求不带工具（tools=[]），物理上不允许模型再"请求工具"，只能基于已有证据作答。
pub const BUDGET_EXHAUSTED_FINALIZE_PROMPT: &str = "本轮工具调用预算已用尽。仅根据以上对话与工具结果，\
给出简洁的最终答复；不要调用或请求工具；除非上面的证据明确显示任务已完成，否则不要声称已完成；\
说明已经做了什么、还剩什么、下一步建议。";
