//! SQLite 存储层：DbActor 单写者约定（所有写入经 &self 连接，调用方串行化）。
//! WAL + busy_timeout 5000ms。表结构按设计定案（task-1/3/4/6/7/8）。
use crate::error::{AppError, AppResult};
use rusqlite::Connection;
use std::path::Path;
use std::sync::Mutex;

pub struct Db {
    conn: Mutex<Connection>,
}

/// 单例入口：`<home>/minibot.db`（home 默认 `~/.minibot`）。
pub fn open(path: &Path) -> AppResult<Db> {
    let conn = Connection::open(path).map_err(AppError::Db)?;
    conn.busy_timeout(std::time::Duration::from_millis(5000))?;
    conn.execute_batch(
        // synchronous=FULL：断电/掉电时每次提交都 fsync，至少不丢已确认的写入。
        // NORMAL 在 WAL 下允许「最近若干事务随 OS 缓存一起蒸发」（结构仍完好）。
        // minibot 写入量低（一次对话几条写），FULL 的额外 1-5ms 完全可接受。
        "PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL; PRAGMA foreign_keys=ON;",
    )?;
    let db = Db {
        conn: Mutex::new(conn),
    };
    db.migrate()?;
    // 老库补列（CREATE TABLE IF NOT EXISTS 不会加列）
    let _ = db.alter_add_column("grants", "expires_at", "INTEGER NOT NULL DEFAULT 0");
    Ok(db)
}

impl Db {
    /// 缺列才补（重复列错误视为成功）；老库升级用，幂等。
    pub fn alter_add_column(&self, table: &str, col: &str, decl: &str) -> AppResult<()> {
        let conn = self.lock();
        let sql = format!("ALTER TABLE {table} ADD COLUMN {col} {decl}");
        match conn.execute(&sql, []) {
            Ok(_) => Ok(()),
            Err(e) => {
                let msg = e.to_string();
                if msg.contains("duplicate column") {
                    Ok(())
                } else {
                    Err(AppError::Db(e))
                }
            }
        }
    }

    pub fn lock(&self) -> std::sync::MutexGuard<'_, Connection> {
        self.conn.lock().unwrap()
    }

    fn migrate(&self) -> AppResult<()> {
        let conn = self.lock();
        conn.execute_batch(r#"
CREATE TABLE IF NOT EXISTS meta (
  key TEXT PRIMARY KEY, value TEXT NOT NULL
);

-- 会话与消息（短期记忆原文，FTS 可选）
CREATE TABLE IF NOT EXISTS short_term_log (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  conv_id TEXT NOT NULL,          -- group:{openid} | c2c:{openid}
  role TEXT NOT NULL,             -- user | assistant | system | tool
  content TEXT NOT NULL,
  msg_id TEXT, ts INTEGER NOT NULL,
  compressed INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS idx_stl_conv ON short_term_log(conv_id, id DESC);

-- 长期记忆（task-3）
CREATE TABLE IF NOT EXISTS memories (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  scope TEXT NOT NULL DEFAULT 'global',   -- global | conv:{id} | sub:{agent}
  conv_id TEXT, user_id TEXT,
  kind TEXT NOT NULL,             -- fact | pref | skill | event
  content TEXT NOT NULL,
  summary TEXT,
  embedding BLOB,                 -- f32 LE
  keywords TEXT NOT NULL DEFAULT '',
  importance REAL NOT NULL DEFAULT 0.5,
  access_count INTEGER NOT NULL DEFAULT 0,
  last_access_ts INTEGER NOT NULL DEFAULT 0,
  created_ts INTEGER NOT NULL,
  status TEXT NOT NULL DEFAULT 'active', -- active | archived | forgotten
  source_id TEXT, ts INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_mem_status ON memories(status, importance DESC);
CREATE VIRTUAL TABLE IF NOT EXISTS memories_fts USING fts5(
  content, summary, keywords,
  content='memories', content_rowid='id', tokenize='trigram'
);
CREATE TRIGGER IF NOT EXISTS memories_ai AFTER INSERT ON memories BEGIN
  INSERT INTO memories_fts(rowid, content, summary, keywords)
  VALUES (new.id, new.content, new.summary, new.keywords);
END;
CREATE TRIGGER IF NOT EXISTS memories_ad AFTER DELETE ON memories BEGIN
  INSERT INTO memories_fts(memories_fts, rowid, content, summary, keywords)
  VALUES ('delete', old.id, old.content, old.summary, old.keywords);
END;

-- 多智能体：信封（先落库再投递，task-7）
CREATE TABLE IF NOT EXISTS agent_messages (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  msg_id TEXT NOT NULL UNIQUE,
  conversation_id TEXT NOT NULL,
  trace_id TEXT NOT NULL,
  from_agent TEXT NOT NULL, to_agent TEXT NOT NULL,
  kind TEXT NOT NULL,             -- TaskAssign|TaskResult|TaskProgress|Interrupt|FinalAnswer|UserMessage|QqEvent
  payload TEXT NOT NULL,          -- JSON
  delivered INTEGER NOT NULL DEFAULT 0,
  ttl_ms INTEGER, created_ts INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_am_to ON agent_messages(to_agent, delivered);

-- 任务九态状态机（revision CAS）
CREATE TABLE IF NOT EXISTS tasks (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  task_key TEXT NOT NULL UNIQUE,
  parent TEXT, title TEXT NOT NULL,
  goal TEXT NOT NULL,
  payload TEXT NOT NULL DEFAULT '{}',  -- JSON 派发载荷
  result TEXT,                         -- JSON 结果
  status TEXT NOT NULL DEFAULT 'Created',
  revision INTEGER NOT NULL DEFAULT 0,
  owner TEXT, lease_until INTEGER,
  created_ts INTEGER NOT NULL, updated_ts INTEGER NOT NULL,
  write_scope TEXT NOT NULL DEFAULT '[]',
  tool_allowlist TEXT NOT NULL DEFAULT '[]',
  budget TEXT NOT NULL DEFAULT '{}'
);

-- 计划节点（task-4）
CREATE TABLE IF NOT EXISTS plan_nodes (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  task_key TEXT NOT NULL,
  node_key TEXT NOT NULL,
  goal TEXT NOT NULL, tool_hint TEXT,
  deps TEXT NOT NULL DEFAULT '[]',    -- JSON node_key[]
  validator TEXT,
  status TEXT NOT NULL DEFAULT 'Pending',
  attempts INTEGER NOT NULL DEFAULT 0,
  result TEXT,
  rollback_note TEXT,
  created_ts INTEGER NOT NULL, updated_ts INTEGER NOT NULL,
  UNIQUE(task_key, node_key)
);

-- 经验（自进化，task-4 反思产物）
CREATE TABLE IF NOT EXISTS experiences (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  scope TEXT NOT NULL DEFAULT 'global',
  task_kind TEXT, content TEXT NOT NULL,
  lesson TEXT NOT NULL,       -- 反思结论（下一步怎么做更好）
  rule TEXT,                  -- ≥3 次同失败归纳出的前置校验规则
  success INTEGER NOT NULL,
  score REAL NOT NULL DEFAULT 0.5,
  created_ts INTEGER NOT NULL
);

-- 模型路由与成本（task-6）
CREATE TABLE IF NOT EXISTS route_log (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  ts INTEGER NOT NULL, conv_id TEXT, trace_id TEXT,
  tier TEXT NOT NULL, model TEXT NOT NULL,
  kind TEXT NOT NULL, ok INTEGER NOT NULL,
  ttft_ms INTEGER, latency_ms INTEGER,
  prompt_tokens INTEGER, completion_tokens INTEGER,
  estimated INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS cost_ledger (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  day TEXT NOT NULL, conv_id TEXT,
  tier TEXT NOT NULL, cost_usd REAL NOT NULL,
  prompt_tokens INTEGER, completion_tokens INTEGER,
  estimated INTEGER NOT NULL DEFAULT 0, ts INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_cost_day ON cost_ledger(day, conv_id);

-- 审计（task-8，可回滚遗忘/工具调用/防护判定）
CREATE TABLE IF NOT EXISTS audit (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  ts INTEGER NOT NULL,
  trace_id TEXT NOT NULL,      -- {session}-{msg_id}-{seq}
  agent_id TEXT NOT NULL,
  kind TEXT NOT NULL,          -- tool_call | guard | memory_forget | memory_restore | llm_route | interrupt
  tool TEXT, args_json TEXT,
  verdict TEXT, reason TEXT,
  msg_id TEXT
);
CREATE INDEX IF NOT EXISTS idx_audit_trace ON audit(trace_id);

-- 工具调用审计（args_hash 仅审计，循环判定在 planner）
CREATE TABLE IF NOT EXISTS tool_calls (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  ts INTEGER NOT NULL, conv_id TEXT, agent_id TEXT,
  tool TEXT NOT NULL, args_hash TEXT NOT NULL,
  ok INTEGER, result_digest TEXT
);

-- 永久授权（确认卡片「永久允许」按钮写入；execute 命中即跳过确认钩子）
-- 永久授权（确认卡片「永久允许」按钮写入；execute 命中即跳过确认钩子）
CREATE TABLE IF NOT EXISTS grants (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  conv_id TEXT NOT NULL,
  user_id TEXT NOT NULL,
  -- 精确工具名，或服务器前缀 `mcp_<server>_`（前缀授权，覆盖该服务器全部工具）
  tool TEXT NOT NULL,
  ts INTEGER NOT NULL,
  -- 0 = 永久；>0 = 会话级授权到期时间（ms epoch）
  expires_at INTEGER NOT NULL DEFAULT 0,
  UNIQUE(conv_id, user_id, tool)
);
CREATE INDEX IF NOT EXISTS idx_grants ON grants(conv_id, user_id);

-- 老库补列（CREATE TABLE IF NOT EXISTS 不会加列）：重复列错误可安全忽略。
-- grants.expires_at 由 open() 里的 alter_add_column 补（见 Db::migrate 尾部）

-- 轮次权限快照：入站消息入队时把当时有效的授权集合钉在 msg_id 上，
-- 之后 revoke / 新 grant 都不追溯已开始的轮次（历史权限不漂移）。
CREATE TABLE IF NOT EXISTS turn_grants (
  msg_id TEXT PRIMARY KEY,
  conv_id TEXT NOT NULL,
  user_id TEXT NOT NULL,
  tools TEXT NOT NULL,
  ts INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_turn_grants_ts ON turn_grants(ts);

-- 用户级定时任务（nanobot cron 同款；name=heartbeat 为受保护系统任务）
CREATE TABLE IF NOT EXISTS cron_jobs (
  id TEXT PRIMARY KEY,
  name TEXT NOT NULL,
  conv_id TEXT NOT NULL DEFAULT '',          -- 投递会话 group:/c2c:；空=heartbeat 动态目标
  user_id TEXT NOT NULL DEFAULT '',          -- 创建者（决定运行时权限）
  schedule_kind TEXT NOT NULL,               -- at | every | cron
  at_ms INTEGER,
  every_ms INTEGER,
  cron_expr TEXT,
  message TEXT NOT NULL DEFAULT '',          -- 到点执行的 agent prompt
  enabled INTEGER NOT NULL DEFAULT 1,
  next_run_ms INTEGER NOT NULL,
  last_run_ms INTEGER,
  run_count INTEGER NOT NULL DEFAULT 0,
  created_ms INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_cron_next ON cron_jobs(enabled, next_run_ms);

-- 上下文快照（会话态）
CREATE TABLE IF NOT EXISTS context_state (
  conv_id TEXT PRIMARY KEY,
  summary_stack TEXT NOT NULL DEFAULT '[]',  -- JSON 摘要数组（新→旧）
  pinned TEXT NOT NULL DEFAULT '{}',         -- JSON pinned 记忆
  msg_count INTEGER NOT NULL DEFAULT 0,
  updated_ts INTEGER NOT NULL
);
"#)?;
        Ok(())
    }

    pub fn now_ms() -> i64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 老库升级路径：同一列补两次不报错（`duplicate column` 视为已存在）。
    #[test]
    fn alter_add_column_is_idempotent() {
        let p = crate::testutil::tmp_path("alter").with_extension("db");
        let db = open(&p).unwrap();
        assert!(
            db.alter_add_column("grants", "expires_at", "INTEGER NOT NULL DEFAULT 0")
                .is_ok()
        );
        assert!(
            db.alter_add_column("grants", "expires_at", "INTEGER NOT NULL DEFAULT 0")
                .is_ok()
        );
        // 新列可写可读
        {
            let conn = db.lock();
            conn.execute(
                "INSERT OR REPLACE INTO grants (conv_id, user_id, tool, expires_at, ts) \
                 VALUES (?1,?2,?3,?4,?5)",
                rusqlite::params!["c2c:t", "u", "shell", 99i64, 1i64],
            )
            .unwrap();
            let got: i64 = conn
                .query_row(
                    "SELECT expires_at FROM grants WHERE tool='shell'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(got, 99);
        }
    }

    #[test]
    fn durability_pragmas_are_applied() {
        let p = crate::testutil::tmp_path("durability").with_extension("db");
        let db = open(&p).unwrap();
        let sync: i64 = db
            .lock()
            .query_row("PRAGMA synchronous", [], |r| r.get(0))
            .unwrap();
        let mode: String = db
            .lock()
            .query_row("PRAGMA journal_mode", [], |r| r.get(0))
            .unwrap();
        // 2 = FULL：断电也不丢已提交事务；wal = 崩溃可回放的日志模式
        assert_eq!(sync, 2, "synchronous 必须是 FULL");
        assert_eq!(mode.to_lowercase(), "wal");
    }
}
