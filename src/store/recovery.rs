//! 断电/崩溃恢复：找出「用户问了、助手没回」的半截会话，供启动时提示重发。
//!
//! 纯 DB 查询，从 `runtime.rs` 迁出（原 :2229-2252）；NOTIFY 逻辑仍在 runtime。

use std::sync::Arc;

use crate::error::AppError;
use crate::store::db::Db;

/// 查出「最后一条用户消息之后没有任何助手回复」的会话（断电/强杀留下的半截对话）。
/// 纯函数：cutoff 之前的历史不算，limit 限制打扰面，按时间倒序。
pub fn unanswered_user_messages(
    db: &Arc<Db>,
    cutoff_ms: i64,
    limit: i64,
) -> Result<Vec<(String, String)>, AppError> {
    let conn = db.lock();
    let mut st = conn
        .prepare(
            "SELECT u.conv_id, u.content FROM short_term_log u \
             WHERE u.role='user' AND u.ts>?1 \
               AND NOT EXISTS (SELECT 1 FROM short_term_log a \
                               WHERE a.conv_id=u.conv_id AND a.role='assistant' AND a.ts>u.ts) \
             ORDER BY u.ts DESC LIMIT ?2",
        )
        .map_err(AppError::db)?;
    let rows = st
        .query_map(rusqlite::params![cutoff_ms, limit], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })
        .map_err(AppError::db)?;
    Ok(rows.filter_map(Result::ok).collect::<Vec<_>>())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn push(db: &Arc<Db>, conv: &str, role: &str, content: &str, ts: i64) {
        db.lock()
        .execute(
            "INSERT INTO short_term_log(conv_id, role, content, msg_id, ts) VALUES(?1,?2,?3,'',?4)",
            rusqlite::params![conv, role, content, ts],
        )
        .unwrap();
    }

    #[test]
    fn only_unanswered_user_messages_are_reported() {
        let (_p, db) = crate::testutil::tmp_db("interrupt");
        let now = Db::now_ms();
        // 已回复的对话：不该被报
        push(&db, "c2c:answered", "user", "旧问题", now - 3000);
        push(&db, "c2c:answered", "assistant", "旧回答", now - 2000);
        // 半截对话：用户问了、助手没回
        push(&db, "c2c:cut", "user", "断电时的问题", now - 1000);
        // 太老的不算
        push(&db, "c2c:stale", "user", "很久以前", now - 48 * 3600 * 1000);

        let got = unanswered_user_messages(&db, now - 24 * 3600 * 1000, 3).unwrap();
        let convs: Vec<&str> = got.iter().map(|(c, _)| c.as_str()).collect();
        assert_eq!(convs, vec!["c2c:cut"]);
    }

    #[test]
    fn limit_caps_the_number_of_conversations() {
        let (_p, db) = crate::testutil::tmp_db("interrupt-limit");
        let now = Db::now_ms();
        for i in 0..5 {
            push(&db, &format!("c2c:{i}"), "user", "hi", now - i * 10);
        }
        assert_eq!(unanswered_user_messages(&db, 0, 3).unwrap().len(), 3);
    }
}
