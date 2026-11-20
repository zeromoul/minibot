//! 工具执行确认链（Write/Irreversible 工具 → IM 回复确认码后才真正执行）。
//!
//! 流程：planner 调用 shell 等 Irreversible 工具 → dispatch 确认钩子在此注册
//! 待确认项并触发 QQ 提示（含确认码）→ 用户回复「confirm <确认码>」（或「confirm」
//! 无码时接受唯一待确认项）/「cancel」→ runtime 短路处理，取出待执行项直接跑。
//! 待确认项 TTL = 1 小时（群聊被动窗口 60min；单聊 5min，但确认回复走新 msg_id 不受限）；
//! 同 conv+user 只保留最新一条。
use serde_json::Value;
use std::collections::HashMap;
use std::sync::Mutex;

/// 确认有效期：群聊被动窗口 60 分钟（旧值 5min 基于已废弃的频道机器人规则）。
pub const CONFIRM_TTL_MS: i64 = 60 * 60 * 1000;

pub struct Pending {
    pub tool: String,
    pub args: Value,
    pub trace_id: String,
    pub msg_id: String,
    pub token: String,
    pub created_ms: i64,
}

#[derive(Default)]
pub struct PendingConfirms {
    map: Mutex<HashMap<String, Pending>>, // key = "{conv}|{user}"
}

fn key(conv: &str, user: &str) -> String {
    format!("{conv}|{user}")
}

impl PendingConfirms {
    pub fn new() -> Self {
        Self::default()
    }

    /// 注册待确认请求，返回 6 位确认码（同 conv+user 覆盖旧的）。
    #[allow(clippy::too_many_arguments)] // 编排入参即语义，拆 struct 反而模糊
    pub fn register(
        &self,
        conv: &str,
        user: &str,
        tool: &str,
        args: Value,
        trace_id: &str,
        msg_id: &str,
        now_ms: i64,
    ) -> String {
        use std::collections::hash_map::DefaultHasher;
        use std::hash::{Hash, Hasher};
        let mut h = DefaultHasher::new();
        (conv, user, tool, now_ms).hash(&mut h);
        let token = format!("{:06}", h.finish() % 1_000_000);
        self.map.lock().unwrap().insert(
            key(conv, user),
            Pending {
                tool: tool.to_string(),
                args,
                trace_id: trace_id.to_string(),
                msg_id: msg_id.to_string(),
                token: token.clone(),
                created_ms: now_ms,
            },
        );
        token
    }

    /// 确认：确认码匹配且未过期 → 取出待执行项。
    pub fn approve(&self, conv: &str, user: &str, token: &str, now_ms: i64) -> Option<Pending> {
        let mut m = self.map.lock().unwrap();
        let p = m.get(&key(conv, user))?;
        if p.token != token || now_ms - p.created_ms > CONFIRM_TTL_MS {
            return None;
        }
        m.remove(&key(conv, user))
    }

    /// 便捷确认：不带确认码时接受唯一待确认项（仍受 TTL 限制）。
    pub fn approve_latest(&self, conv: &str, user: &str, now_ms: i64) -> Option<Pending> {
        let mut m = self.map.lock().unwrap();
        let p = m.get(&key(conv, user))?;
        if now_ms - p.created_ms > CONFIRM_TTL_MS {
            return None;
        }
        m.remove(&key(conv, user))
    }

    /// 取消当前待确认项。
    pub fn cancel(&self, conv: &str, user: &str) -> Option<Pending> {
        self.map.lock().unwrap().remove(&key(conv, user))
    }

    /// 查看当前待确认（tool, token），过期视为不存在。
    pub fn peek(&self, conv: &str, user: &str, now_ms: i64) -> Option<(String, String)> {
        let m = self.map.lock().unwrap();
        let p = m.get(&key(conv, user))?;
        if now_ms - p.created_ms > CONFIRM_TTL_MS {
            return None;
        }
        Some((p.tool.clone(), p.token.clone()))
    }
}

/// 永久授权持久层（SQLite grants 表）：确认卡片「永久允许」按钮写入，
/// RuntimeExecutor 判定命中即跳过确认钩子直接执行。按 conv+user+tool 唯一。
pub struct ConfirmGrants {
    db: std::sync::Arc<crate::store::db::Db>,
}

impl ConfirmGrants {
    pub fn new(db: std::sync::Arc<crate::store::db::Db>) -> Self {
        Self { db }
    }

    /// 是否已永久授权（命中即免确认）。
    pub fn is_granted(&self, conv: &str, user: &str, tool: &str) -> bool {
        self.db
            .lock()
            .query_row(
                "SELECT 1 FROM grants WHERE conv_id=?1 AND user_id=?2 AND tool=?3",
                rusqlite::params![conv, user, tool],
                |_| Ok(()),
            )
            .is_ok()
    }

    /// 写入永久授权（重复写无害，UNIQUE 冲突忽略）。
    pub fn grant(&self, conv: &str, user: &str, tool: &str) {
        let _ = self.db.lock().execute(
            "INSERT OR IGNORE INTO grants(conv_id, user_id, tool, ts) VALUES(?1, ?2, ?3, ?4)",
            rusqlite::params![conv, user, tool, crate::store::db::Db::now_ms()],
        );
    }
    /// 撤销永久授权；返回是否确实存在过。
    pub fn revoke(&self, conv: &str, user: &str, tool: &str) -> bool {
        self.db
            .lock()
            .execute(
                "DELETE FROM grants WHERE conv_id=?1 AND user_id=?2 AND tool=?3",
                rusqlite::params![conv, user, tool],
            )
            .map(|n| n > 0)
            .unwrap_or(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn register_and_approve_roundtrip() {
        let pc = PendingConfirms::new();
        let token = pc.register(
            "c1",
            "u1",
            "shell",
            json!({"command":"dir"}),
            "t1",
            "m1",
            1000,
        );
        assert_eq!(token.len(), 6);
        let p = pc.approve("c1", "u1", &token, 2000).unwrap();
        assert_eq!(p.tool, "shell");
        assert!(pc.approve("c1", "u1", &token, 2000).is_none()); // 取出后消失
    }

    #[test]
    fn wrong_token_rejected() {
        let pc = PendingConfirms::new();
        pc.register("c", "u", "shell", json!({}), "t", "m", 0);
        assert!(pc.approve("c", "u", "000000", 10).is_none());
        assert!(pc.peek("c", "u", 10).is_some());
    }

    #[test]
    fn expiry_rejected() {
        let pc = PendingConfirms::new();
        let token = pc.register("c", "u", "shell", json!({}), "t", "m", 0);
        assert!(pc.approve("c", "u", &token, CONFIRM_TTL_MS + 1).is_none());
        assert!(pc.peek("c", "u", CONFIRM_TTL_MS + 1).is_none());
    }

    #[test]
    fn per_user_isolation_and_cancel() {
        let pc = PendingConfirms::new();
        pc.register("g", "alice", "shell", json!({}), "t", "m", 0);
        // bob 无待确认项
        assert!(pc.approve_latest("g", "bob", 1).is_none());
        // alice 可取消
        assert!(pc.cancel("g", "alice").is_some());
        assert!(pc.cancel("g", "alice").is_none());
    }

    #[test]
    fn grants_persist_and_revoke() {
        let (_path, db) = crate::testutil::tmp_db("confirm_grants");
        let g = ConfirmGrants::new(db);
        assert!(!g.is_granted("c1", "u1", "shell"));
        g.grant("c1", "u1", "shell");
        assert!(g.is_granted("c1", "u1", "shell"));
        // 重复写无害
        g.grant("c1", "u1", "shell");
        assert!(g.is_granted("c1", "u1", "shell"));
        // 其他 conv/user/tool 不受影响
        assert!(!g.is_granted("c1", "u1", "files_write"));
        assert!(!g.is_granted("c2", "u1", "shell"));
        assert!(!g.is_granted("c1", "u2", "shell"));
        // 撤销后失效，再撤销返回 false
        assert!(g.revoke("c1", "u1", "shell"));
        assert!(!g.is_granted("c1", "u1", "shell"));
        assert!(!g.revoke("c1", "u1", "shell"));
    }
}
