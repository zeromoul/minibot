//! 多智能体协作：星型 Supervisor/Worker（task-7 设计，dist/DESIGN-NOTES.md）。
//! 信封先落 agent_messages 再投递；任务九态 revision CAS；lease TTL 30s；
//! reap_orphans 30s；中断级联 DFS 2s 未 ack→abort；子 Agent 间禁直连。

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::error::AppError;
use crate::store::db::Db;

pub const LEASE_TTL: Duration = Duration::from_secs(30);
pub const HEARTBEAT_EVERY: Duration = Duration::from_secs(10);
pub const REAP_INTERVAL: Duration = Duration::from_secs(30);
pub const INTERRUPT_ACK_GRACE: Duration = Duration::from_secs(2);
pub const STALL_ROUNDS: usize = 3;
pub const PROGRESS_MIN_INTERVAL: Duration = Duration::from_secs(10);
pub const PROGRESS_MAX_PER_MSG: usize = 5;

/// 双向信封。子 Agent 间禁直连：to 只允许 "supervisor" 或自身。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentEnvelope {
    pub msg_id: String,
    pub conversation_id: String,
    pub trace_id: String,
    pub from: String,
    pub to: String,
    pub kind: EnvelopeKind,
    pub payload: serde_json::Value,
    #[serde(default)]
    pub ttl_ms: Option<u64>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "PascalCase")]
pub enum EnvelopeKind {
    TaskAssign,
    TaskResult,
    TaskProgress,
    Interrupt,
    FinalAnswer,
    UserMessage,
    QqEvent,
}

/// 任务九态状态机。
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum TaskStatus {
    Created,
    Dispatched,
    Running,
    WaitingSubtask,
    AwaitingReview,
    Completed,
    Failed,
    Cancelled,
    Orphaned,
}

impl TaskStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            TaskStatus::Created => "Created",
            TaskStatus::Dispatched => "Dispatched",
            TaskStatus::Running => "Running",
            TaskStatus::WaitingSubtask => "WaitingSubtask",
            TaskStatus::AwaitingReview => "AwaitingReview",
            TaskStatus::Completed => "Completed",
            TaskStatus::Failed => "Failed",
            TaskStatus::Cancelled => "Cancelled",
            TaskStatus::Orphaned => "Orphaned",
        }
    }
    pub fn parse(s: &str) -> TaskStatus {
        match s {
            "Dispatched" => TaskStatus::Dispatched,
            "Running" => TaskStatus::Running,
            "WaitingSubtask" => TaskStatus::WaitingSubtask,
            "AwaitingReview" => TaskStatus::AwaitingReview,
            "Completed" => TaskStatus::Completed,
            "Failed" => TaskStatus::Failed,
            "Cancelled" => TaskStatus::Cancelled,
            "Orphaned" => TaskStatus::Orphaned,
            _ => TaskStatus::Created,
        }
    }
    /// 终态集合。
    pub fn is_terminal(&self) -> bool {
        matches!(
            self,
            TaskStatus::Completed | TaskStatus::Failed | TaskStatus::Cancelled
        )
    }
}

/// 派发载荷。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DispatchPayload {
    pub goal: String,
    #[serde(default)]
    pub context_refs: Vec<String>,
    #[serde(default)]
    pub tool_allowlist: Vec<String>,
    /// glob 模式列表，Worker 只允许写匹配路径。
    #[serde(default)]
    pub write_scope: Vec<String>,
    /// 命名人格（`<home>/persona/<name>.md`）；空则用 worker.md / SOUL.md。
    #[serde(default)]
    pub persona: Option<String>,
    #[serde(default)]
    pub budget: Budget,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Budget {
    #[serde(default = "default_max_turns")]
    pub max_turns: u32,
    #[serde(default = "default_max_tokens")]
    pub max_tokens: u64,
    #[serde(default = "default_deadline")]
    pub deadline_ms: u64,
}
fn default_max_turns() -> u32 {
    24
}
fn default_max_tokens() -> u64 {
    50_000
}
fn default_deadline() -> u64 {
    300_000
}

/// 任务结果。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskResult {
    pub task_key: String,
    pub status: TaskStatus,
    pub result_summary: String,
    #[serde(default)]
    pub artifacts: Vec<Artifact>,
    #[serde(default)]
    pub evidence: Vec<String>,
    #[serde(default)]
    pub next_suggestions: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Artifact {
    pub path: String,
    pub sha256: String,
}

/// 用户角色映射（task-8）：admin 才能触发 shell / 子 Agent。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    Admin,
    Member,
    Guest,
}

pub fn role_of(user_openid: &str, admin_ids: &[String]) -> Role {
    if admin_ids.iter().any(|a| a == user_openid) {
        Role::Admin
    } else if user_openid.is_empty() {
        Role::Guest
    } else {
        Role::Member
    }
}

impl Role {
    pub fn can_spawn_subagent(&self) -> bool {
        matches!(self, Role::Admin)
    }
    pub fn can_use_shell(&self) -> bool {
        matches!(self, Role::Admin)
    }
}

/// 信封 + 任务持久化操作。全部经 Db 单写者（WAL）。
#[derive(Clone)]
pub struct AgentStore {
    db: Arc<Db>,
}

impl AgentStore {
    pub fn new(db: Arc<Db>) -> Self {
        Self { db }
    }

    /// 先落库再「投递」（runtime 的 mailbox 读取 delivered=0 行）。
    pub fn post_envelope(&self, env: &AgentEnvelope) -> Result<(), AppError> {
        let payload = serde_json::to_string(&env.payload).map_err(AppError::Json)?;
        let conn = self.db.lock();
        conn.execute(
            "INSERT OR IGNORE INTO agent_messages(msg_id, conversation_id, trace_id, from_agent, to_agent, kind, payload, ttl_ms, created_ts)
             VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9)",
            rusqlite::params![
                env.msg_id,
                env.conversation_id,
                env.trace_id,
                env.from,
                env.to,
                format!("{:?}", env.kind),
                payload,
                env.ttl_ms.map(|t| t as i64),
                Db::now_ms()
            ],
        )
        .map_err(|e| AppError::db(format!("post_envelope: {e}")))?;
        Ok(())
    }

    /// 拉取某 agent 的未投递信封并标记 delivered=1。
    pub fn fetch_inbox(&self, agent: &str, limit: usize) -> Result<Vec<AgentEnvelope>, AppError> {
        let out = {
            let conn = self.db.lock();
            let mut rows = conn
                .prepare(
                    "SELECT msg_id, conversation_id, trace_id, from_agent, to_agent, kind, payload, ttl_ms
                     FROM agent_messages WHERE to_agent=?1 AND delivered=0
                     ORDER BY id ASC LIMIT ?2",
                )
                .map_err(|e| AppError::db(format!("fetch_inbox: {e}")))?;
            let mapped = rows
                .query_map(rusqlite::params![agent, limit as i64], |r| {
                    let kind_s: String = r.get(5)?;
                    let payload_s: String = r.get(6)?;
                    Ok((
                        r.get::<_, String>(0)?, // msg_id
                        r.get::<_, String>(1)?, // conversation_id
                        r.get::<_, String>(2)?, // trace_id
                        r.get::<_, String>(3)?, // from
                        r.get::<_, String>(4)?, // to
                        kind_s,
                        payload_s,
                    ))
                })
                .map_err(|e| AppError::db(format!("fetch_inbox map: {e}")))?;
            let mut out = Vec::new();
            for row in mapped {
                let (msg_id, conversation_id, trace_id, from, to, kind_s, payload_s) =
                    row.map_err(|e| AppError::db(format!("fetch_inbox row: {e}")))?;
                let kind = match kind_s.as_str() {
                    "TaskAssign" => EnvelopeKind::TaskAssign,
                    "TaskResult" => EnvelopeKind::TaskResult,
                    "TaskProgress" => EnvelopeKind::TaskProgress,
                    "Interrupt" => EnvelopeKind::Interrupt,
                    "FinalAnswer" => EnvelopeKind::FinalAnswer,
                    "UserMessage" => EnvelopeKind::UserMessage,
                    _ => EnvelopeKind::QqEvent,
                };
                let payload = serde_json::from_str(&payload_s).unwrap_or(serde_json::Value::Null);
                out.push(AgentEnvelope {
                    msg_id,
                    conversation_id,
                    trace_id,
                    from,
                    to,
                    kind,
                    payload,
                    ttl_ms: None,
                });
            }
            out
        };
        // 标记已投递（独立锁作用域，避免与查询嵌套）
        {
            let conn = self.db.lock();
            conn.execute(
                "UPDATE agent_messages SET delivered=1 WHERE to_agent=?1 AND delivered=0",
                rusqlite::params![agent],
            )
            .map_err(|e| AppError::db(format!("fetch_inbox mark: {e}")))?;
        }
        Ok(out)
    }

    /// 创建任务（Created）。
    pub fn create_task(
        &self,
        task_key: &str,
        parent: Option<&str>,
        title: &str,
        goal: &str,
        payload: &DispatchPayload,
    ) -> Result<(), AppError> {
        let conn = self.db.lock();
        conn.execute(
            "INSERT OR IGNORE INTO tasks(task_key, parent, title, goal, payload, write_scope, tool_allowlist, budget, status, revision, created_ts, updated_ts)
             VALUES(?1,?2,?3,?4,?5,?6,?7,?8,'Created',0,?9,?9)",
            rusqlite::params![
                task_key,
                parent,
                title,
                goal,
                serde_json::to_string(&serde_json::json!({"goal": payload.goal, "context_refs": payload.context_refs}))
                    .unwrap_or_else(|_| "{}".into()),
                serde_json::to_string(&payload.write_scope).unwrap_or_else(|_| "[]".into()),
                serde_json::to_string(&payload.tool_allowlist).unwrap_or_else(|_| "[]".into()),
                serde_json::to_string(&payload.budget).unwrap_or_else(|_| "{}".into()),
                Db::now_ms()
            ],
        )
        .map_err(|e| AppError::db(format!("create_task: {e}")))?;
        Ok(())
    }

    /// revision CAS 状态转移：UPDATE … WHERE revision=?；0 行 = CAS 冲突。
    pub fn transition(
        &self,
        task_key: &str,
        expected_revision: i64,
        new_status: TaskStatus,
        owner: Option<&str>,
        lease_until_ms: Option<i64>,
        result: Option<&TaskResult>,
    ) -> Result<bool, AppError> {
        let conn = self.db.lock();
        let n = if let Some(res) = result {
            let res_json = serde_json::to_string(res)
                .map_err(AppError::Json)?;
            conn.execute(
                "UPDATE tasks SET status=?1, revision=revision+1, owner=COALESCE(?2,owner), lease_until=?3, result=?4, updated_ts=?5
                 WHERE task_key=?6 AND revision=?7",
                rusqlite::params![
                    new_status.as_str(),
                    owner,
                    lease_until_ms,
                    res_json,
                    Db::now_ms(),
                    task_key,
                    expected_revision
                ],
            )
        } else {
            conn.execute(
                "UPDATE tasks SET status=?1, revision=revision+1, owner=COALESCE(?2,owner), lease_until=?3, updated_ts=?4
                 WHERE task_key=?5 AND revision=?6",
                rusqlite::params![
                    new_status.as_str(),
                    owner,
                    lease_until_ms,
                    Db::now_ms(),
                    task_key,
                    expected_revision
                ],
            )
        }
        .map_err(|e| AppError::db(format!("transition: {e}")))?;
        Ok(n > 0)
    }

    /// 心跳续租（CAS，仅 Running 任务）。
    pub fn heartbeat(&self, task_key: &str, expected_revision: i64) -> Result<bool, AppError> {
        let until = (Db::now_ms()) + LEASE_TTL.as_millis() as i64;
        let conn = self.db.lock();
        let n = conn
            .execute(
                "UPDATE tasks SET lease_until=?1, revision=revision+1, updated_ts=?2
                 WHERE task_key=?3 AND revision=?4 AND status IN ('Running','WaitingSubtask','AwaitingReview')",
                rusqlite::params![until, Db::now_ms(), task_key, expected_revision],
            )
            .map_err(|e| AppError::db(format!("heartbeat: {e}")))?;
        Ok(n > 0)
    }

    /// 执行中租约续期：按 owner+Running 续 lease（不占 revision，供心跳 ticker 调用）。
    /// 返回 false = 任务已不是本 owner 的 Running（被中断/终结/重派），调用方应停止续租。
    pub fn renew_lease(&self, task_key: &str, owner: &str) -> Result<bool, AppError> {
        let conn = self.db.lock();
        let until = Db::now_ms() + LEASE_TTL.as_millis() as i64;
        let n = conn
            .execute(
                "UPDATE tasks SET lease_until=?1, updated_ts=?2
                 WHERE task_key=?3 AND owner=?4 AND status='Running'",
                rusqlite::params![until, Db::now_ms(), task_key, owner],
            )
            .map_err(|e| AppError::db(format!("renew_lease: {e}")))?;
        Ok(n > 0)
    }

    /// 消息保留期清除：已投递信封按保留天数删；未投递且超过宽限期的死信一并删。
    /// 返回删除行数。由 maintenance_loop 周期调用，防 agent_messages 无限膨胀。
    pub fn purge_messages(
        &self,
        delivered_keep_days: i64,
        undelivered_grace_days: i64,
    ) -> Result<usize, AppError> {
        let now = Db::now_ms();
        let conn = self.db.lock();
        let delivered_cut = now - delivered_keep_days * 86_400_000;
        let undelivered_cut = now - undelivered_grace_days * 86_400_000;
        let n1 = conn
            .execute(
                "DELETE FROM agent_messages WHERE delivered=1 AND created_ts < ?1",
                rusqlite::params![delivered_cut],
            )
            .map_err(|e| AppError::db(format!("purge_messages delivered: {e}")))?;
        let n2 = conn
            .execute(
                "DELETE FROM agent_messages WHERE delivered=0 AND created_ts < ?1",
                rusqlite::params![undelivered_cut],
            )
            .map_err(|e| AppError::db(format!("purge_messages undelivered: {e}")))?;
        Ok(n1 + n2)
    }

    /// 终结任务保留期清除：Completed/Failed/Cancelled/Orphaned 且 updated_ts 超过
    /// 保留期的任务连同其 plan_nodes 一起删。返回删除任务数。
    pub fn purge_tasks(&self, keep_days: i64) -> Result<usize, AppError> {
        let cut = Db::now_ms() - keep_days * 86_400_000;
        let conn = self.db.lock();
        conn.execute(
            "DELETE FROM plan_nodes WHERE task_key IN (
                SELECT task_key FROM tasks
                 WHERE status IN ('Completed','Failed','Cancelled','Orphaned') AND updated_ts < ?1)",
            rusqlite::params![cut],
        )
        .map_err(|e| AppError::db(format!("purge_tasks plan_nodes: {e}")))?;
        let n = conn
            .execute(
                "DELETE FROM tasks
                  WHERE status IN ('Completed','Failed','Cancelled','Orphaned') AND updated_ts < ?1",
                rusqlite::params![cut],
            )
            .map_err(|e| AppError::db(format!("purge_tasks: {e}")))?;
        Ok(n)
    }

    /// reap_orphans：租约过期的非终态任务 → Orphaned（由 Supervisor 周期调用）。
    pub fn reap_orphans(&self) -> Result<Vec<String>, AppError> {
        let now = Db::now_ms();
        let conn = self.db.lock();
        let keys: Vec<String> = {
            let mut st = conn
                .prepare(
                    "SELECT task_key FROM tasks
                     WHERE lease_until IS NOT NULL AND lease_until < ?1
                       AND status IN ('Dispatched','Running','WaitingSubtask','AwaitingReview')",
                )
                .map_err(|e| AppError::db(format!("reap query: {e}")))?;

            st.query_map(rusqlite::params![now], |r| r.get::<_, String>(0))
                .map_err(|e| AppError::db(format!("reap map: {e}")))?
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| AppError::db(format!("reap collect: {e}")))?
        };
        for k in &keys {
            conn.execute(
                "UPDATE tasks SET status='Orphaned', revision=revision+1, updated_ts=?1 WHERE task_key=?2",
                rusqlite::params![now, k],
            )
            .map_err(|e| AppError::db(format!("reap set: {e}")))?;
        }
        Ok(keys)
    }

    /// 读任务当前 revision / status（CAS 前置读取）。
    pub fn get_task(
        &self,
        task_key: &str,
    ) -> Result<Option<(i64, TaskStatus, Option<String>)>, AppError> {
        let conn = self.db.lock();
        let mut st = conn
            .prepare("SELECT revision, status, owner FROM tasks WHERE task_key=?1")
            .map_err(|e| AppError::db(format!("get_task: {e}")))?;
        let mut rows = st
            .query_map(rusqlite::params![task_key], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    TaskStatus::parse(&r.get::<_, String>(1)?),
                    r.get::<_, Option<String>>(2)?,
                ))
            })
            .map_err(|e| AppError::db(format!("get_task map: {e}")))?;
        match rows.next() {
            Some(Ok(v)) => Ok(Some(v)),
            Some(Err(e)) => Err(AppError::db(format!("get_task row: {e}"))),
            None => Ok(None),
        }
    }

    /// 子任务键列表（中断级联 DFS 用）。
    /// 在 worker-{1..count} 中选 Running 任务最少的一个（全空闲返回 worker-1）。
    /// 并行派发用：主 Agent spawn_task 不指定 worker 时自动负载均衡。
    pub fn least_loaded_worker(&self, prefix: &str, count: usize) -> Result<String, AppError> {
        let conn = self.db.lock();
        let mut st = conn
            .prepare(&format!(
                "SELECT owner, COUNT(*) AS n FROM tasks WHERE status='Running' AND owner LIKE '{prefix}%' GROUP BY owner"
            ))
            .map_err(|e| AppError::db(format!("least_loaded: {e}")))?;
        let mut counts: HashMap<String, i64> = HashMap::new();
        let rows = st
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))
            .map_err(|e| AppError::db(format!("least_loaded: {e}")))?;
        for row in rows {
            let (k, c) = row.map_err(|e| AppError::db(format!("least_loaded: {e}")))?;
            counts.insert(k, c);
        }
        drop(st);
        let mut best = 1usize;
        let mut best_n = i64::MAX;
        for i in 1..=count.max(1) {
            let n = counts.get(&format!("{prefix}{i}")).copied().unwrap_or(0);
            if n < best_n {
                best_n = n;
                best = i;
            }
        }
        Ok(format!("{prefix}{best}"))
    }

    pub fn children_of(&self, task_key: &str) -> Result<Vec<String>, AppError> {
        let conn = self.db.lock();
        let mut st = conn
            .prepare("SELECT task_key FROM tasks WHERE parent=?1")
            .map_err(|e| AppError::db(format!("children: {e}")))?;
        let v = st
            .query_map(rusqlite::params![task_key], |r| r.get::<_, String>(0))
            .map_err(|e| AppError::db(format!("children map: {e}")))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| AppError::db(format!("children collect: {e}")))?;
        Ok(v)
    }
}

/// Supervisor：创建任务 → 派发 → 周期 reap；中断级联（DFS 逐级发 Interrupt，2s 未 ack → abort）。
pub struct Supervisor {
    pub store: AgentStore,
    pub self_name: String,
}

impl Supervisor {
    pub fn new(db: Arc<Db>, self_name: &str) -> Self {
        Self {
            store: AgentStore::new(db),
            self_name: self_name.to_string(),
        }
    }

    /// 创建并派发一个子任务（先落库 Created，再 transition Dispatched + 发信封）。
    #[allow(clippy::too_many_arguments)] // 派发语义字段全为独立必填项
    pub fn dispatch(
        &self,
        task_key: &str,
        title: &str,
        goal: &str,
        payload: &DispatchPayload,
        worker: &str,
        conversation_id: &str,
        trace_id: &str,
    ) -> Result<(), AppError> {
        self.store
            .create_task(task_key, Some(&self.self_name), title, goal, payload)?;
        let (rev, _, _) = self
            .store
            .get_task(task_key)?
            .ok_or_else(|| AppError::Fatal("task vanished after create".into()))?;
        if !self.store.transition(
            task_key,
            rev,
            TaskStatus::Dispatched,
            Some(worker),
            None,
            None,
        )? {
            return Err(AppError::Fatal("dispatch CAS conflict".into()));
        }
        let env = AgentEnvelope {
            msg_id: format!("m-{}-{}", task_key, Db::now_ms()),
            conversation_id: conversation_id.to_string(),
            trace_id: trace_id.to_string(),
            from: self.self_name.clone(),
            to: worker.to_string(),
            kind: EnvelopeKind::TaskAssign,
            payload: serde_json::to_value(payload).map_err(AppError::Json)?,
            ttl_ms: Some(payload.budget.deadline_ms),
        };
        self.store.post_envelope(&env)
    }

    /// 中断级联：DFS 给子树发 Interrupt；调用方负责 2s 后对未 ack 的任务 abort（transition Cancelled）。
    pub fn interrupt_cascade(
        &self,
        root_task: &str,
        conversation_id: &str,
        trace_id: &str,
    ) -> Result<Vec<String>, AppError> {
        let mut stack = vec![root_task.to_string()];
        let mut touched = Vec::new();
        while let Some(k) = stack.pop() {
            let (rev, status, _) = match self.store.get_task(&k)? {
                Some(v) => v,
                None => continue,
            };
            if status.is_terminal() {
                continue;
            }
            self.store
                .transition(&k, rev, TaskStatus::Cancelled, None, None, None)?;
            let env = AgentEnvelope {
                msg_id: format!("i-{}-{}", k, Db::now_ms()),
                conversation_id: conversation_id.to_string(),
                trace_id: trace_id.to_string(),
                from: self.self_name.clone(),
                to: k.clone(),
                kind: EnvelopeKind::Interrupt,
                payload: serde_json::json!({"task_key": k, "grace_ms": INTERRUPT_ACK_GRACE.as_millis() as u64}),
                ttl_ms: Some(INTERRUPT_ACK_GRACE.as_millis() as u64),
            };
            self.store.post_envelope(&env)?;
            touched.push(k.clone());
            for c in self.store.children_of(&k)? {
                stack.push(c);
            }
        }
        Ok(touched)
    }

    /// 周期清理孤儿任务。
    pub fn reap(&self) -> Result<Vec<String>, AppError> {
        self.store.reap_orphans()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_db() -> (std::path::PathBuf, Arc<Db>) {
        crate::testutil::tmp_db("agent")
    }

    #[test]
    fn task_status_roundtrip() {
        for s in [
            TaskStatus::Created,
            TaskStatus::Running,
            TaskStatus::Orphaned,
            TaskStatus::Completed,
        ] {
            assert_eq!(TaskStatus::parse(s.as_str()), s);
        }
        assert!(TaskStatus::Completed.is_terminal());
        assert!(!TaskStatus::Running.is_terminal());
    }

    #[test]
    fn role_mapping() {
        let admins = vec!["ABC".to_string()];
        assert_eq!(role_of("ABC", &admins), Role::Admin);
        assert!(Role::Admin.can_spawn_subagent());
        assert_eq!(role_of("xyz", &admins), Role::Member);
        assert!(!Role::Member.can_use_shell());
        assert_eq!(role_of("", &admins), Role::Guest);
    }

    #[test]
    fn envelope_post_fetch() {
        let (_p, db) = tmp_db();
        let store = AgentStore::new(db);
        let env = AgentEnvelope {
            msg_id: "m1".into(),
            conversation_id: "c1".into(),
            trace_id: "t1".into(),
            from: "supervisor".into(),
            to: "w1".into(),
            kind: EnvelopeKind::TaskAssign,
            payload: serde_json::json!({"goal": "g"}),
            ttl_ms: Some(1000),
        };
        store.post_envelope(&env).unwrap();
        let inbox = store.fetch_inbox("w1", 10).unwrap();
        assert_eq!(inbox.len(), 1);
        assert_eq!(inbox[0].kind, EnvelopeKind::TaskAssign);
        assert_eq!(inbox[0].payload["goal"], "g");
        // 二次拉取为空
        assert!(store.fetch_inbox("w1", 10).unwrap().is_empty());
    }

    #[test]
    fn task_cas_transition() {
        let (_p, db) = tmp_db();
        let sup = Supervisor::new(db, "supervisor");
        let payload = DispatchPayload {
            goal: "do x".into(),
            context_refs: vec![],
            tool_allowlist: vec!["web_fetch".into()],
            write_scope: vec!["out/*.md".into()],
            persona: None,
            budget: Budget::default(),
        };
        sup.dispatch("t1", "title", "do x", &payload, "w1", "c1", "tr1")
            .unwrap();
        let (rev, st, owner) = sup.store.get_task("t1").unwrap().unwrap();
        assert_eq!(st, TaskStatus::Dispatched);
        assert_eq!(owner.as_deref(), Some("w1"));
        // CAS 正常转移
        assert!(
            sup.store
                .transition("t1", rev, TaskStatus::Running, Some("w1"), None, None)
                .unwrap()
        );
        // 陈旧 revision → 冲突
        assert!(
            !sup.store
                .transition("t1", rev, TaskStatus::Completed, None, None, None)
                .unwrap()
        );
    }

    #[test]
    fn purge_messages_and_tasks() {
        let (_p, db) = tmp_db();
        let sup = Supervisor::new(db, "supervisor");
        let payload = DispatchPayload {
            goal: "g".into(),
            context_refs: vec![],
            tool_allowlist: vec![],
            write_scope: vec![],
            persona: None,
            budget: Budget::default(),
        };
        sup.dispatch("t1", "t", "g", &payload, "worker-1", "c1", "tr1")
            .unwrap();
        // 未投递信封：宽限 1 天 → 存活；delivered 保留 0 天（无已投递）→ 删 0 条
        assert_eq!(sup.store.purge_messages(0, 1).unwrap(), 0);
        // 投递后：delivered=1，保留 0 天 → 全删（先错开毫秒，避免 created==cut 边界漏删）
        sup.store.fetch_inbox("worker-1", 10).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(5));
        assert_eq!(sup.store.purge_messages(0, 1).unwrap(), 1);
        // 终结任务：keep_days=-1（cut 在未来）→ 删除 t1 + plan_nodes
        let (rev, _, _) = sup.store.get_task("t1").unwrap().unwrap();
        sup.store
            .transition("t1", rev, TaskStatus::Cancelled, None, None, None)
            .unwrap();
        // 毫秒精度：确保 updated_ms 与 cut 不落在同一毫秒（并行测试下偶发同毫秒导致 < 边界失败）
        std::thread::sleep(std::time::Duration::from_millis(5));
        assert_eq!(sup.store.purge_tasks(-1).unwrap(), 1);
        assert!(sup.store.get_task("t1").unwrap().is_none());
    }

    #[test]
    fn renew_lease_extends_running_only() {
        let (_p, db) = tmp_db();
        let sup = Supervisor::new(db, "supervisor");
        let payload = DispatchPayload {
            goal: "g".into(),
            context_refs: vec![],
            tool_allowlist: vec![],
            write_scope: vec![],
            persona: None,
            budget: Budget::default(),
        };
        sup.dispatch("t1", "t", "g", &payload, "worker-1", "c1", "tr1")
            .unwrap();
        // 错 owner / 非 Running → false
        assert!(!sup.store.renew_lease("t1", "worker-2").unwrap());
        // Running + 正 owner → true，lease 续到未来
        let (rev, _, _) = sup.store.get_task("t1").unwrap().unwrap();
        sup.store
            .transition(
                "t1",
                rev,
                TaskStatus::Running,
                Some("worker-1"),
                Some(Db::now_ms() - 1000), // 已过期的租约
                None,
            )
            .unwrap();
        assert!(sup.store.renew_lease("t1", "worker-1").unwrap());
        let (_, status, _) = sup.store.get_task("t1").unwrap().unwrap();
        assert_eq!(status, TaskStatus::Running);
        // 终结后 → false
        let (rev2, _, _) = sup.store.get_task("t1").unwrap().unwrap();
        sup.store
            .transition("t1", rev2, TaskStatus::Cancelled, None, None, None)
            .unwrap();
        assert!(!sup.store.renew_lease("t1", "worker-1").unwrap());
    }

    #[test]
    fn least_loaded_worker_balances() {
        let (_p, db) = tmp_db();
        let sup = Supervisor::new(db, "supervisor");
        let payload = DispatchPayload {
            goal: "do x".into(),
            context_refs: vec![],
            tool_allowlist: vec![],
            write_scope: vec![],
            persona: None,
            budget: Budget::default(),
        };
        // 全空闲 → worker-1
        assert_eq!(
            sup.store.least_loaded_worker("worker-", 4).unwrap(),
            "worker-1"
        );
        // worker-1 领一个 Running → 均衡器应选 worker-2
        sup.dispatch("t1", "t", "g", &payload, "worker-1", "c1", "tr1")
            .unwrap();
        let (rev, _, _) = sup.store.get_task("t1").unwrap().unwrap();
        sup.store
            .transition("t1", rev, TaskStatus::Running, Some("worker-1"), None, None)
            .unwrap();
        assert_eq!(
            sup.store.least_loaded_worker("worker-", 4).unwrap(),
            "worker-2"
        );
        // worker-2 也领一个 → worker-3/4 空闲，均衡器选 worker-3
        sup.dispatch("t2", "t", "g", &payload, "worker-2", "c1", "tr1")
            .unwrap();
        let (rev2, _, _) = sup.store.get_task("t2").unwrap().unwrap();
        sup.store
            .transition(
                "t2",
                rev2,
                TaskStatus::Running,
                Some("worker-2"),
                None,
                None,
            )
            .unwrap();
        assert_eq!(
            sup.store.least_loaded_worker("worker-", 4).unwrap(),
            "worker-3"
        );
        // 限 2 个 worker 时两者并列 1，取先者 worker-1
        assert_eq!(
            sup.store.least_loaded_worker("worker-", 2).unwrap(),
            "worker-1"
        );
    }

    #[test]
    fn interrupt_cascade_cancels() {
        let (_p, db) = tmp_db();
        let sup = Supervisor::new(db, "supervisor");
        let p = DispatchPayload {
            goal: "g".into(),
            context_refs: vec![],
            tool_allowlist: vec![],
            write_scope: vec![],
            persona: None,
            budget: Budget::default(),
        };
        sup.dispatch("t1", "a", "a", &p, "w1", "c", "t").unwrap();
        sup.dispatch("t2", "b", "b", &p, "w2", "c", "t").unwrap();
        // t2 的 parent 设为 t1：直接 UPDATE parent 字段
        {
            let conn = sup.store.db.lock();
            conn.execute(
                "UPDATE tasks SET parent='t1' WHERE task_key='t2'",
                rusqlite::params![],
            )
            .unwrap();
        }
        let touched = sup.interrupt_cascade("t1", "c", "t").unwrap();
        assert_eq!(touched.len(), 2);
        let (_, s1, _) = sup.store.get_task("t1").unwrap().unwrap();
        let (_, s2, _) = sup.store.get_task("t2").unwrap().unwrap();
        assert_eq!(s1, TaskStatus::Cancelled);
        assert_eq!(s2, TaskStatus::Cancelled);
    }
}
