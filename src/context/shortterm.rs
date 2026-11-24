//! 短期记忆写入（与 runtime 解耦，供 cron/heartbeat 等非 turn 路径复用）。

use std::sync::Arc;

use crate::error::{AppError, AppResult};
use crate::store::db::Db;

/// 追加一条短期记忆（conv/role/content/msg_id/ts）。
pub fn append_short_term(
    db: &Arc<Db>,
    conv_id: &str,
    role: &str,
    content: &str,
    msg_id: &str,
) -> AppResult<()> {
    db.lock()
        .execute(
            "INSERT INTO short_term_log(conv_id, role, content, msg_id, ts) VALUES(?1,?2,?3,?4,?5)",
            rusqlite::params![conv_id, role, content, msg_id, Db::now_ms()],
        )
        .map_err(AppError::db)?;
    Ok(())
}
