//! LLM 回复协议解析（`{"text":...,"media":[...]}`，容忍 ```json 围栏，非 JSON 整体兜底）。
//!
//! 从 `runtime.rs` 迁出（原 :1691-1716）；投递仍在 qq 出站层。

use serde_json::Value;
/// 解析 LLM 回复（nanobot 同款协议）：JSON {"text":..., "media":[...]}；
/// 容忍 ```json 围栏；非 JSON 输出整体按纯文本兜底。
pub fn parse_reply_json(seg: &str) -> (String, Vec<String>) {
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

/// 清洗模型泄漏进正文的工具调用标记（`<tool_call>…<arg_key>…<arg_value>…`）。
///
/// 实测两种泄漏形态（模型把训练期的文本工具格式当成了回复协议）：
/// 1. 截断收尾：正文 + 完整或被截断的标记尾巴（清理 = 删标记段）；
/// 2. 开头泄漏：`<tool_call>shell<arg_key>command</arg_key><arg_value>echo …` 后面
///    直接接真正的答案（保留 `<arg_value>` 之后的正文，再剥掉开头一段命令残片）。
///
/// 完整成对的 `<tool_call>…</tool_call>` 整段删除；无闭合的从标记处截尾。
pub fn sanitize_tool_markup(text: &str) -> String {
    const OPEN: &str = "<tool_call>";
    const CLOSE: &str = "</tool_call>";
    if !text.contains(OPEN) {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    loop {
        let Some(i) = rest.find(OPEN) else {
            out.push_str(rest);
            break;
        };
        out.push_str(&rest[..i]);
        let after = &rest[i + OPEN.len()..];
        match after.find(CLOSE) {
            // 完整块：整段丢弃，后续文本继续扫描
            Some(j) => {
                rest = &after[j + CLOSE.len()..];
            }
            // 无闭合（截断泄漏）：丢弃标记本身；若正文以标记开头（前面没有已投递
            // 的正文），保留 <arg_value> 之后的真实答案；否则截尾丢弃
            None => {
                if out.trim().is_empty()
                    && let Some(k) = after.find("<arg_value>")
                {
                    let tail = &after[k + "<arg_value>".len()..];
                    out.push_str(&strip_leading_command_fragment(tail));
                }
                break;
            }
        }
    }
    out.trim().to_string()
}

/// `<arg_value>` 之后若以命令残片开头（如 `echo "=== 78先说结论：…`），剥到第一段
/// 非 ASCII（通常是中文正文起点）为止；找不到或太远（>120 字符）则原样保留。
fn strip_leading_command_fragment(s: &str) -> String {
    let chars: Vec<char> = s.chars().collect();
    let cut = chars
        .iter()
        .take(120)
        .position(|c| !c.is_ascii())
        .unwrap_or(chars.len());
    chars[cut..].iter().collect()
}
#[cfg(test)]
mod tests {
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
    fn sanitize_keeps_plain_text_untouched() {
        let s = "正常回答，含 <arg_value> 字样的说明也不动。";
        assert_eq!(sanitize_tool_markup(s), s);
    }

    #[test]
    fn sanitize_drops_complete_tool_call_block() {
        let s = "日志里有关键细节：UDP 走了代理。\n<tool_call>shell<arg_key>command</arg_key>\
                 <arg_value>echo \"=== DNS Hijack\"</arg_value></tool_call>";
        assert_eq!(sanitize_tool_markup(s), "日志里有关键细节：UDP 走了代理。");
    }

    #[test]
    fn sanitize_truncates_unterminated_tail() {
        let s = "先说结论：配置没问题。\n<tool_call>shell<arg_key>command</arg_key>\
                 <arg_value>echo \"=== DNS Hij";
        assert_eq!(sanitize_tool_markup(s), "先说结论：配置没问题。");
    }

    #[test]
    fn sanitize_leading_leak_keeps_answer_after_arg_value() {
        // 2025-11-25 实测形态：泄漏标记开头 + <arg_value> 命令残片 + 真正的答案
        let s = "<tool_call>shell<arg_key>command</arg_key>\
                 <arg_value>echo \"=== 78先说结论：这个端口转发你配不了。";
        assert_eq!(sanitize_tool_markup(s), "先说结论：这个端口转发你配不了。");
    }

    #[test]
    fn sanitize_leading_leak_without_arg_value_drops_all() {
        let s = "<tool_call>shell<arg_key>command</arg_key>";
        assert_eq!(sanitize_tool_markup(s), "");
    }
}
