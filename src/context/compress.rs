//! 短期窗口压缩（task-3）：窗口超阈值 → 旧半段 LLM 摘要 ≤300 tok 入摘要栈，
//! 原文先落 short_term_log 再置 compressed=1；LLM 不可用则用确定性摘录兜底。
use crate::context::budget::estimate_tokens;
use crate::llm::client::LlmClient;
use crate::store::db::Db;
use rusqlite::params;

pub const SUMMARY_MAX_TOKENS: usize = 300;

pub struct Compression<'a> {
    db: &'a Db,
}

impl<'a> Compression<'a> {
    pub fn new(db: &'a Db) -> Self {
        Self { db }
    }

    /// 触发判定：未压缩消息数 > short_max 时压缩旧半段。async：LLM 摘要在锁外完成。
    pub async fn maybe_compress(
        &self,
        conv_id: &str,
        short_max: usize,
        llm: Option<&LlmClient>,
    ) -> rusqlite::Result<bool> {
        let (old_ids, raw) = {
            let conn = self.db.lock();
            let mut stmt = conn.prepare(
                "SELECT id, role, content FROM short_term_log WHERE conv_id=?1 AND compressed=0 ORDER BY id",
            )?;
            let rows: Vec<(i64, String, String)> = stmt
                .query_map(params![conv_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
                .collect::<Result<_, _>>()?;
            if rows.len() <= short_max {
                return Ok(false);
            }
            let split = rows.len() - short_max / 2;
            let old: Vec<&(i64, String, String)> = rows[..split].iter().collect();
            let raw = old
                .iter()
                .map(|(_, role, c)| format!("{role}: {c}"))
                .collect::<Vec<_>>()
                .join("\n");
            (old.iter().map(|(id, _, _)| *id).collect::<Vec<_>>(), raw)
        };

        // 1) 原文已落 short_term_log（本表即原文），先算摘要再标记（锁外调 LLM）
        let summary = match llm {
            Some(llm) => match llm
                .complete_small(&format!(
                    "把以下对话压缩为不超过 300 token 的要点摘要，保留事实、决定、未完成事项：\n{raw}"
                ))
                .await
            {
                Ok(s) if !s.trim().is_empty() => s.trim().to_string(),
                _ => naive_summary(&raw),
            },
            None => naive_summary(&raw),
        };
        let summary = truncate_tokens(&summary, SUMMARY_MAX_TOKENS);

        // 2) 入摘要栈（新→旧数组头插）
        {
            let conn = self.db.lock();
            conn.execute(
                "INSERT INTO context_state(conv_id, summary_stack, updated_ts) VALUES(?1, json_array(?2), ?3)
                 ON CONFLICT(conv_id) DO UPDATE SET summary_stack = json_insert(summary_stack, '$[0]', ?2), updated_ts=?3",
                params![conv_id, summary, Db::now_ms()],
            )?;
            // 3) 标记压缩
            for id in &old_ids {
                conn.execute(
                    "UPDATE short_term_log SET compressed=1 WHERE id=?1",
                    params![id],
                )?;
            }
        }
        Ok(true)
    }

    /// 该会话当前是否真的压得动：未压缩条数 > short_max。
    /// `idle_conv_ids` 的门槛（n ≥ min_msgs）比这里宽（min_msgs 可小于 short_max），
    /// 不先查这一步会让维护循环每 tick 为压不动的会话白建一次 LLM 客户端。
    pub fn has_compressible(&self, conv_id: &str, short_max: usize) -> rusqlite::Result<bool> {
        let conn = self.db.lock();
        let n: i64 = conn.query_row(
            "SELECT COUNT(*) FROM short_term_log WHERE conv_id=?1 AND compressed=0",
            params![conv_id],
            |r| r.get(0),
        )?;
        Ok(n > short_max as i64)
    }

    /// 空闲会话列表（AutoCompact 同款）：最近一条消息 ts 距 now 超过
    /// idle_minutes、且未压缩条数 ≥ min_msgs 的 conv_id。nanobot 语义：
    /// 空闲时后台压，而不是等下一条消息进来才压。
    pub fn idle_conv_ids(
        &self,
        idle_minutes: u64,
        min_msgs: usize,
    ) -> rusqlite::Result<Vec<String>> {
        if idle_minutes == 0 {
            return Ok(Vec::new());
        }
        let conn = self.db.lock();
        let cutoff = Db::now_ms() - (idle_minutes.saturating_mul(60_000) as i64);
        let mut stmt = conn.prepare(
            "SELECT conv_id, COUNT(*) AS n, MAX(ts) AS last_ts
             FROM short_term_log WHERE compressed=0
             GROUP BY conv_id HAVING MAX(ts) <= ?1 AND n >= ?2",
        )?;
        let it = stmt.query_map(params![cutoff, min_msgs as i64], |r| r.get::<_, String>(0))?;
        it.collect::<Result<Vec<_>, _>>()
    }

    /// 取会话上下文窗口段：摘要栈（旧→新）+ 未压缩原文。
    pub fn window_segment(&self, conv_id: &str, budget: usize) -> rusqlite::Result<Vec<String>> {
        let conn = self.db.lock();
        let mut seg: Vec<String> = Vec::new();
        if let Ok(stack) = conn.query_row(
            "SELECT summary_stack FROM context_state WHERE conv_id=?1",
            params![conv_id],
            |r| r.get::<_, String>(0),
        ) && let Ok(arr) = serde_json::from_str::<Vec<String>>(&stack)
        {
            for s in arr.iter().rev() {
                seg.push(format!("[早期摘要] {s}"));
            }
        }
        let mut stmt = conn.prepare(
            "SELECT role, content FROM short_term_log WHERE conv_id=?1 AND compressed=0 ORDER BY id",
        )?;
        let rows: Vec<(String, String)> = stmt
            .query_map(params![conv_id], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<Result<_, _>>()?;
        for (role, c) in rows {
            seg.push(format!("{role}: {c}"));
        }
        // 从后往前裁
        let mut used = 0usize;
        let mut keep = Vec::new();
        for item in seg.iter().rev() {
            let t = estimate_tokens(item);
            if used + t > budget {
                break;
            }
            used += t;
            keep.push(item.clone());
        }
        keep.reverse();
        Ok(keep)
    }
}

/// 离线兜底：保留最近若干条的截断原文。
fn naive_summary(raw: &str) -> String {
    let lines: Vec<&str> = raw.lines().collect();
    let n = lines.len().min(8);
    let tail: Vec<String> = lines[lines.len() - n..]
        .iter()
        .map(|l| {
            let t: String = l.chars().take(60).collect();
            t.to_string()
        })
        .collect();
    format!("（离线摘录，共{}条）{}", lines.len(), tail.join(" | "))
}

fn truncate_tokens(s: &str, max: usize) -> String {
    let mut out = String::new();
    for c in s.chars() {
        if estimate_tokens(&out) >= max {
            break;
        }
        out.push(c);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::db::open;
    #[test]
    fn test_compress_offline() {
        let dir = std::env::temp_dir().join(format!("mb_compress_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = open(&dir.join("t.db")).unwrap();
        for i in 0..40 {
            db.lock()
                .execute(
                    "INSERT INTO short_term_log(conv_id, role, content, ts) VALUES('g1','user',?1,?2)",
                    params![format!("消息{i}内容内容内容内容"), crate::store::db::Db::now_ms()],
                )
                .unwrap();
        }
        let c = Compression::new(&db);
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let compressed = rt.block_on(c.maybe_compress("g1", 24, None)).unwrap();
        assert!(compressed);
        let seg = c.window_segment("g1", 4000).unwrap();
        assert!(seg.iter().any(|s| s.starts_with("[早期摘要]")));
        std::fs::remove_dir_all(&dir).ok();
    }
}
