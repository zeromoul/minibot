//! 事件级去重（QQ 可能对同一事件重发）。容量 4096，满了整体清空（重启即清）。
//!
//! 从 `runtime.rs` 迁出（原 :1592-1606）。

use std::collections::HashSet;

static SEEN: std::sync::Mutex<Option<HashSet<String>>> = std::sync::Mutex::new(None);

/// true=首次出现；false=重复事件。容量 4096，满了整体清空（重启即清，够用）。
pub async fn mark_seen(key: &str) -> bool {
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
