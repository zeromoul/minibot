//! 协议级熔断：同一「供应商 + 端点 + 协议」连续失败就短期跳过。
//!
//! 与 `RouterState`（整条链路降级到 small 模型）互补：这里只针对**单个协议**，
//! 目的是别让每次发言都先撞一遍已知不通的协议（Responses 端点 404、
//! Anthropic 端点在 OpenAI 网关上 400、图片被拒 415 …）。
//! 键含 api_base：同一供应商名在不同网关上的可用协议可以不同。

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// 连续失败多少次后打开熔断
pub(crate) const FAILURE_THRESHOLD: u32 = 2;
/// 熔断打开后跳过多久（秒）
pub(crate) const COOLDOWN_SECS: u64 = 300;

#[derive(Debug, Clone)]
struct Entry {
    fails: u32,
    open_until: Option<Instant>,
}

/// 进程内共享的协议熔断表（`Arc<Circuit>` 挂在 LlmClient 上）。
#[derive(Debug, Default)]
pub(crate) struct Circuit {
    map: Mutex<HashMap<String, Entry>>,
}

fn key(provider: &str, base: &str, protocol: &str) -> String {
    format!("{provider}|{base}|{protocol}")
}

impl Circuit {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// 熔断打开时返回剩余冷却秒数（向上取整，至少 1）。
    pub(crate) fn open_for(&self, provider: &str, base: &str, protocol: &str) -> Option<u64> {
        let map = self.map.lock().ok()?;
        let e = map.get(&key(provider, base, protocol))?;
        let until = e.open_until?;
        let now = Instant::now();
        if until <= now {
            return None;
        }
        let ms = until.duration_since(now).as_millis();
        Some(ms.div_ceil(1000).max(1) as u64)
    }

    /// 记一次失败；返回 true 表示本次刚刚打开熔断（调用方据此打一条 WARN）。
    pub(crate) fn record_failure(&self, provider: &str, base: &str, protocol: &str) -> bool {
        let Ok(mut map) = self.map.lock() else {
            return false;
        };
        let e = map.entry(key(provider, base, protocol)).or_insert(Entry {
            fails: 0,
            open_until: None,
        });
        e.fails = e.fails.saturating_add(1);
        if e.fails >= FAILURE_THRESHOLD && e.open_until.is_none() {
            e.open_until = Some(Instant::now() + Duration::from_secs(COOLDOWN_SECS));
            return true;
        }
        false
    }

    /// 成功即清零（一次成功说明协议本身没问题）。
    pub(crate) fn record_success(&self, provider: &str, base: &str, protocol: &str) {
        if let Ok(mut map) = self.map.lock() {
            map.remove(&key(provider, base, protocol));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opens_after_threshold_and_reports_remaining() {
        let c = Circuit::new();
        assert!(c.open_for("openai", "https://x/v1", "responses").is_none());
        assert!(!c.record_failure("openai", "https://x/v1", "responses"));
        assert!(c.open_for("openai", "https://x/v1", "responses").is_none());
        assert!(c.record_failure("openai", "https://x/v1", "responses"));
        let left = c.open_for("openai", "https://x/v1", "responses").unwrap();
        assert!(left > 0 && left <= COOLDOWN_SECS, "left={left}");
    }

    #[test]
    fn success_clears_and_keys_are_scoped_per_protocol_and_base() {
        let c = Circuit::new();
        c.record_failure("openai", "https://x/v1", "responses");
        c.record_failure("openai", "https://x/v1", "responses");
        assert!(c.open_for("openai", "https://x/v1", "responses").is_some());
        // 别的协议、别的端点不受影响
        assert!(c.open_for("openai", "https://x/v1", "chat").is_none());
        assert!(c.open_for("openai", "https://y/v1", "responses").is_none());
        // 成功清零
        c.record_success("openai", "https://x/v1", "responses");
        assert!(c.open_for("openai", "https://x/v1", "responses").is_none());
    }

    #[test]
    fn repeated_failures_do_not_reopen_already_open_entry() {
        let c = Circuit::new();
        c.record_failure("p", "b", "chat");
        assert!(c.record_failure("p", "b", "chat"));
        assert!(!c.record_failure("p", "b", "chat"));
        assert!(!c.record_failure("p", "b", "chat"));
    }
}
