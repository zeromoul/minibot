//! 多步目标启发式：命中即走 Planner（解析失败会自动降级纯 ReAct）。
//!
//! 从 `runtime.rs` 迁出（原 :1607-1622）。

/// 多步目标启发式：触发 Planner（task-4：解析失败会自动降级纯 ReAct，不会卡死）。
pub fn wants_plan(s: &str) -> bool {
    let s = s.trim();
    let long = s.chars().count() > 24;
    long && (s.starts_with("任务")
        || s.contains("规划")
        || s.contains("分步")
        || s.contains("然后")
        || s.contains("并且"))
}
