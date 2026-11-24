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
}
