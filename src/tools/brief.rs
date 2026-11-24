//! 工具结果摘要：把 dispatch 的成功 envelope 压成给用户看的简短文本。
//!
//! 从 `runtime.rs` 迁出（原 :1581-1587）。

use serde_json::Value;

pub fn value_brief(v: &Value) -> String {
    match v.get("data") {
        Some(d) if d.is_string() => d.as_str().unwrap_or("").to_string(),
        Some(d) => serde_json::to_string_pretty(d).unwrap_or_else(|_| d.to_string()),
        None => serde_json::to_string_pretty(v).unwrap_or_else(|_| v.to_string()),
    }
}
