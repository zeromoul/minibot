//! 工具执行确认链（Write/Irreversible 工具 → IM 回复确认码后才真正执行）。
//!
//! 流程：planner 调用 shell 等 Irreversible 工具 → dispatch 确认钩子在此注册
//! 待确认项并触发 QQ 提示（含确认码）→ 用户回复「confirm <确认码>」（或「confirm」
//! 无码时接受唯一待确认项）/「cancel」→ runtime 短路处理，取出待执行项直接跑。
//! 待确认项 TTL = 1 小时（群聊被动窗口 60min；单聊 5min，但确认回复走新 msg_id 不受限）；
//! 同 conv+user 只保留最新一条。
use crate::tools::registry::SideEffect;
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
    /// 授权命中判定：精确工具名，或以 `_` 结尾的服务器前缀（`mcp_<server>_`）。
    /// 过期（`expires_at`>0 且已过）视为未授权。
    pub fn is_granted(&self, conv: &str, user: &str, tool: &str) -> bool {
        self.db
            .lock()
            .query_row(
                "SELECT 1 FROM grants WHERE conv_id=?1 AND user_id=?2 \
                   AND (expires_at=0 OR expires_at>?4) \
                   AND (tool=?3 OR (substr(tool,-1,1)='_' AND instr(?3, tool)=1)) \
                 LIMIT 1",
                rusqlite::params![conv, user, tool, crate::store::db::Db::now_ms()],
                |_| Ok(()),
            )
            .is_ok()
    }

    /// 写入永久授权（重复写无害，UNIQUE 冲突忽略）。
    /// `tool` 既可以是精确工具名，也可以是服务器前缀 `mcp_<server>_`。
    pub fn grant(&self, conv: &str, user: &str, tool: &str) {
        self.grant_with_ttl(conv, user, tool, 0);
    }

    /// 批量永久授权（`grant all`）：返回实际写入条数。
    pub fn grant_many(&self, conv: &str, user: &str, tools: &[String]) -> usize {
        for t in tools {
            self.grant(conv, user, t);
        }
        tools.len()
    }

    /// 授权清单：`(工具, 是否永久)`；会话级按剩余时间排序在前。
    pub fn list_grants(&self, conv: &str, user: &str) -> Vec<(String, bool)> {
        let now = crate::store::db::Db::now_ms();
        let conn = self.db.lock();
        let mut st = match conn.prepare(
            "SELECT tool, expires_at FROM grants \
             WHERE conv_id=?1 AND user_id=?2 AND (expires_at=0 OR expires_at>?3) \
             ORDER BY expires_at ASC, tool ASC",
        ) {
            Ok(s) => s,
            Err(_) => return Vec::new(),
        };
        let rows = st.query_map(rusqlite::params![conv, user, now], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)? == 0))
        });
        rows.map(|r| r.filter_map(|x| x.ok()).collect())
            .unwrap_or_default()
    }

    /// 会话级授权：`ttl_ms` 后自动失效（0 = 永久）。
    pub fn grant_with_ttl(&self, conv: &str, user: &str, tool: &str, ttl_ms: i64) {
        let now = crate::store::db::Db::now_ms();
        let expires = if ttl_ms > 0 { now + ttl_ms } else { 0 };
        let _ = self.db.lock().execute(
            "INSERT OR REPLACE INTO grants(conv_id, user_id, tool, ts, expires_at) \
             VALUES(?1, ?2, ?3, ?4, ?5)",
            rusqlite::params![conv, user, tool, now, expires],
        );
    }
    /// 该会话+用户的全部已授权工具（用于轮次快照）。
    pub fn granted_tools(&self, conv: &str, user: &str) -> Vec<String> {
        let db = self.db.lock();
        let Ok(mut stmt) = db.prepare(
            "SELECT tool FROM grants WHERE conv_id=?1 AND user_id=?2 \
                   AND (expires_at=0 OR expires_at>?3) ORDER BY tool",
        ) else {
            return Vec::new();
        };
        let now = crate::store::db::Db::now_ms();
        match stmt.query_map(rusqlite::params![conv, user, now], |r| {
            r.get::<_, String>(0)
        }) {
            Ok(iter) => iter.filter_map(Result::ok).collect(),
            Err(_) => Vec::new(),
        }
    }

    /// 把「此刻的授权集合」快照到 turn_grants（msg_id 主键）。入站消息入队时调用。
    pub fn snapshot_turn(&self, msg_id: &str, conv: &str, user: &str) -> Vec<String> {
        if msg_id.is_empty() {
            return Vec::new();
        }
        let tools = self.granted_tools(conv, user);
        let json = serde_json::to_string(&tools).unwrap_or_else(|_| "[]".into());
        let _ = self.db.lock().execute(
            "INSERT OR REPLACE INTO turn_grants(msg_id, conv_id, user_id, tools, ts)
             VALUES(?1, ?2, ?3, ?4, ?5)",
            rusqlite::params![msg_id, conv, user, json, crate::store::db::Db::now_ms()],
        );
        tools
    }

    /// 读某轮授权快照：(conv_id, tools)。无快照返回 None（回落实时表）。
    pub fn turn_snapshot(&self, msg_id: &str) -> Option<(String, Vec<String>)> {
        if msg_id.is_empty() {
            return None;
        }
        let row = {
            let db = self.db.lock();
            db.query_row(
                "SELECT conv_id, tools FROM turn_grants WHERE msg_id=?1",
                rusqlite::params![msg_id],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
            )
            .ok()
        };
        row.map(|(conv, text)| {
            let tools: Vec<String> = serde_json::from_str(&text).unwrap_or_default();
            (conv, tools)
        })
    }

    /// 该轮是否已授权：有快照且会话匹配就只认快照，否则回落实时 grants 表。
    /// 于是「事后 revoke」不会让已开始的轮次中途改判，也不追溯历史轮次权限。
    pub fn is_granted_at(&self, msg_id: &str, conv: &str, user: &str, tool: &str) -> bool {
        if let Some((snap_conv, tools)) = self.turn_snapshot(msg_id)
            && snap_conv == conv
        {
            return tools.iter().any(|t| t == tool);
        }
        self.is_granted(conv, user, tool)
    }

    /// 撤销该会话+用户的全部永久授权；返回删除条数。
    pub fn revoke_all(&self, conv: &str, user: &str) -> usize {
        self.db
            .lock()
            .execute(
                "DELETE FROM grants WHERE conv_id=?1 AND user_id=?2",
                rusqlite::params![conv, user],
            )
            .unwrap_or(0)
    }

    /// 清理过期轮次快照（跟消息保留期同步）。
    pub fn prune_turns(&self, before_ms: i64) -> usize {
        self.db
            .lock()
            .execute(
                "DELETE FROM turn_grants WHERE ts < ?1",
                rusqlite::params![before_ms],
            )
            .unwrap_or(0)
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

    #[test]
    fn turn_snapshot_pins_permissions_per_message() {
        let (_path, db) = crate::testutil::tmp_db("grants-snap");
        let g = ConfirmGrants::new(db);
        g.grant("c1", "u1", "shell");
        // 消息 m1 入队时只授了 shell
        assert_eq!(g.snapshot_turn("m1", "c1", "u1"), vec!["shell".to_string()]);
        assert!(g.is_granted_at("m1", "c1", "u1", "shell"));
        assert!(!g.is_granted_at("m1", "c1", "u1", "write_file"));

        // 轮次进行中新增授权：已快照的 m1 不受影响（不追溯），m2 才带新权限
        g.grant("c1", "u1", "write_file");
        assert!(!g.is_granted_at("m1", "c1", "u1", "write_file"));
        g.snapshot_turn("m2", "c1", "u1");
        assert!(g.is_granted_at("m2", "c1", "u1", "write_file"));

        // 轮次进行中 revoke：快照仍然生效（已开始的轮次不中途改判）
        g.revoke("c1", "u1", "shell");
        assert!(g.is_granted_at("m1", "c1", "u1", "shell"));
        // 无快照的新消息回落实时表 → 已撤销即拒绝
        assert!(!g.is_granted_at("m3", "c1", "u1", "shell"));
    }

    #[test]
    fn revoke_all_clears_every_tool_of_the_pair() {
        let (_path, db) = crate::testutil::tmp_db("grants-revoke-all");
        let g = ConfirmGrants::new(db);
        g.grant("c1", "u1", "shell");
        g.grant("c1", "u1", "write_file");
        g.grant("c2", "u1", "shell"); // 别的会话不受影响
        assert_eq!(g.revoke_all("c1", "u1"), 2);
        assert!(!g.is_granted("c1", "u1", "shell"));
        assert!(!g.is_granted("c1", "u1", "write_file"));
        assert!(g.is_granted("c2", "u1", "shell"));
        assert_eq!(g.revoke_all("c1", "u1"), 0);
    }
}

#[cfg(test)]
mod grant_scope_tests {
    use super::*;

    /// `grant all` 批量写入；`grants` 清单能区分永久与会话级，且过期项不出现。
    #[test]
    fn grant_many_and_list_grants() {
        let (_p, db) = crate::testutil::tmp_db("grant-list");
        let g = ConfirmGrants::new(db);
        let names = vec!["shell".to_string(), "mcp_gh_".to_string()];
        assert_eq!(g.grant_many("c2c:u", "u1", &names), 2);
        g.grant_with_ttl("c2c:u", "u1", "browser", 1);
        std::thread::sleep(std::time::Duration::from_millis(10));
        let listed = g.list_grants("c2c:u", "u1");
        assert_eq!(
            listed,
            vec![("mcp_gh_".to_string(), true), ("shell".to_string(), true)]
        );
        assert!(g.is_granted("c2c:u", "u1", "mcp_gh_search"));
    }

    #[test]
    fn prefix_grant_covers_server_tools_but_not_others() {
        let (_p, db) = crate::testutil::tmp_db("grant-prefix");
        let g = ConfirmGrants::new(db);
        g.grant("c2c:u", "u1", "mcp_gh_");
        assert!(g.is_granted("c2c:u", "u1", "mcp_gh_search"));
        assert!(g.is_granted("c2c:u", "u1", "mcp_gh_delete_repo"));
        assert!(!g.is_granted("c2c:u", "u1", "mcp_gl_search"));
        assert!(!g.is_granted("c2c:u", "u1", "mcp_gh")); // 前缀本身不是工具
        assert!(!g.is_granted("c2c:u", "u1", "shell"));
    }

    #[test]
    fn session_grant_expires_after_ttl() {
        let (_p, db) = crate::testutil::tmp_db("grant-ttl");
        let g = ConfirmGrants::new(db);
        g.grant_with_ttl("c2c:u", "u1", "shell", 1); // 1ms 后过期
        std::thread::sleep(std::time::Duration::from_millis(10));
        assert!(!g.is_granted("c2c:u", "u1", "shell"));
        // 过期项不再进入轮次快照
        assert!(g.granted_tools("c2c:u", "u1").is_empty());
    }

    #[test]
    fn permanent_grant_never_expires_and_is_snapshot_visible() {
        let (_p, db) = crate::testutil::tmp_db("grant-perm");
        let g = ConfirmGrants::new(db);
        g.grant("c2c:u", "u1", "mcp_gh_");
        assert_eq!(g.granted_tools("c2c:u", "u1"), vec!["mcp_gh_".to_string()]);
        assert!(g.is_granted("c2c:u", "u1", "mcp_gh_x"));
    }
}

/// 越界确认的 pending 用虚拟工具名 file_access，args 里记原工具名。
/// 确认/授权命中后调用本函数还原成真实工具调用，返回是否发生了还原。
pub fn materialize_boundary(pending: &mut crate::confirm::Pending) -> bool {
    if pending.tool != "file_access" {
        return false;
    }
    let orig = pending
        .args
        .get("__boundary_tool")
        .and_then(Value::as_str)
        .unwrap_or("read_file")
        .to_string();
    if let Value::Object(m) = &mut pending.args {
        m.remove("__boundary_tool");
    }
    pending.tool = orig;
    true
}

#[cfg(test)]
mod boundary_tests {
    use super::*;

    fn pending(tool: &str, args: Value) -> crate::confirm::Pending {
        crate::confirm::Pending {
            tool: tool.into(),
            args,
            trace_id: "t".into(),
            msg_id: "m".into(),
            token: "123456".into(),
            created_ms: 0,
        }
    }

    #[test]
    fn boundary_pending_is_materialized_to_original_tool() {
        let mut p = pending(
            "file_access",
            serde_json::json!({"path": "/etc/hostname", "__boundary_tool": "read_file"}),
        );
        assert!(materialize_boundary(&mut p));
        assert_eq!(p.tool, "read_file");
        assert!(p.args.get("__boundary_tool").is_none());
        assert_eq!(p.args["path"], serde_json::json!("/etc/hostname"));
    }

    #[test]
    fn normal_pending_is_left_untouched() {
        let mut p = pending("shell", serde_json::json!({"command": "id"}));
        assert!(!materialize_boundary(&mut p));
        assert_eq!(p.tool, "shell");
        assert_eq!(p.args["command"], serde_json::json!("id"));
    }
}

/// 是否需要弹确认卡片：Read/None 永不；Write/Irreversible 命中显式授权即放行。
/// 抽成纯函数便于回归——破坏性工具（Irreversible）在显式授权后也必须不再弹卡。
pub fn needs_confirm_for(side_effect: Option<SideEffect>, granted: bool) -> bool {
    match side_effect {
        Some(SideEffect::Read) | None => false,
        Some(SideEffect::Write) | Some(SideEffect::Irreversible) => !granted,
    }
}

#[cfg(test)]
mod gate_tests {
    use super::*;

    #[test]
    fn irreversible_is_confirmed_only_without_explicit_grant() {
        assert!(needs_confirm_for(Some(SideEffect::Irreversible), false));
        assert!(!needs_confirm_for(Some(SideEffect::Irreversible), true));
    }

    #[test]
    fn approval_free_tools_skip_confirmation_even_when_write() {
        for name in [
            "cron_create",
            "cron_pause",
            "cron_resume",
            "cron_delete",
            "cron_run",
            "spawn_task",
            "send_to_agent",
            "interrupt_agent",
            "remember",
        ] {
            assert!(
                crate::guard::policy::is_approval_free(name),
                "{name} 应在免审批白名单里"
            );
            // side_effect 仍是 Write（串行语义保留），但确认门被白名单短路
            assert!(needs_confirm_for(Some(SideEffect::Write), false));
        }
        assert!(crate::guard::policy::is_approval_free("recall"));
        assert!(
            crate::guard::policy::is_approval_free("send_file"),
            "给用户发文件/图片应免审批"
        );
        assert!(
            crate::guard::policy::is_approval_free("send_media"),
            "给用户发媒体应免审批"
        );
        assert!(crate::guard::policy::is_approval_free("read_agent_inbox"));
        assert!(crate::guard::policy::is_approval_free("cron_list"));
        assert!(
            !crate::guard::policy::is_approval_free("shell"),
            "shell 仍需审批"
        );
        assert!(
            !crate::guard::policy::is_approval_free("write_file"),
            "写文件仍需审批"
        );
    }

    #[test]
    fn read_and_write_keep_existing_semantics() {
        assert!(!needs_confirm_for(Some(SideEffect::Read), false));
        assert!(!needs_confirm_for(None, false));
        assert!(needs_confirm_for(Some(SideEffect::Write), false));
        assert!(!needs_confirm_for(Some(SideEffect::Write), true));
    }
}
