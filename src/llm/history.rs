//! 工具循环的 messages 预算：超限时整组丢弃最旧的工具往来。
/// 工具循环历史预算：超限时从最旧处整组丢弃「assistant(tool_calls)+紧随的全部 tool 结果」，
/// 永远保留 msgs[0]（system）与 msgs[1]（首条 user）。整组丢弃是硬要求——只删 tool 结果或
/// 只删 assistant 都会让上游报 400（tool 消息必须回应前一条 assistant 的 tool_calls）。
pub fn trim_tool_history(msgs: &mut Vec<serde_json::Value>, budget_chars: usize) {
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
