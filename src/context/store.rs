//! 长期记忆存储与检索（task-3 定案）：
//! 检索 = 向量路（cos，带加权项）+ BM25 路（FTS5）双路 TOP_N=32 → RRF 1/(60+rank) → top8。
//! 遗忘独立评分：<0.25 → archived；archived 超 30d → forgotten；全部写 audit 可回滚。
use crate::context::embedder::{Embedding, keywords};
use crate::store::db::Db;
use rusqlite::params;
use serde::{Deserialize, Serialize};

pub const TOP_N_PER_PATH: usize = 32;
pub const TOP_K_FUSED: usize = 8;
pub const RRF_K: f32 = 60.0;
pub const FORGET_THRESHOLD: f32 = 0.25;
pub const ARCHIVE_TO_FORGET_DAYS: i64 = 30;
pub const STALE_DAYS: i64 = 30;
pub const STALE_PENALTY: f32 = 0.1;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MemoryHit {
    pub id: i64,
    pub content: String,
    pub summary: Option<String>,
    pub kind: String,
    pub score: f32,
}

#[derive(Debug)]
struct MemRow {
    id: i64,
    content: String,
    summary: Option<String>,
    kind: String,
    importance: f32,
    access_count: i64,
    created_ts: i64,
    last_access_ts: i64,
    embedding: Option<Vec<u8>>,
}

fn now_ms() -> i64 {
    crate::store::db::Db::now_ms()
}

pub struct MemoryStore<'a> {
    db: &'a Db,
}

impl<'a> MemoryStore<'a> {
    pub fn new(db: &'a Db) -> Self {
        Self { db }
    }

    /// 写入一条长期记忆（scope: global | conv:{id} | sub:{agent_id}）。
    #[allow(clippy::too_many_arguments)] // 字段一一对应 memories 表列
    pub fn add(
        &self,
        scope: &str,
        conv_id: &str,
        user_id: &str,
        kind: &str,
        content: &str,
        summary: &str,
        emb: Option<&Embedding>,
        importance: f32,
        source_id: &str,
    ) -> rusqlite::Result<i64> {
        let emb_blob: Option<Vec<u8>> =
            emb.map(|e| e.vec.iter().flat_map(|f| f.to_le_bytes()).collect());
        let ts = now_ms();
        let kw = keywords(content);
        let conn = self.db.lock();
        conn.execute(
            "INSERT INTO memories(scope, conv_id, user_id, kind, content, summary, embedding, keywords, importance, created_ts, last_access_ts, source_id, ts)
             VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?10,?11,?10)",
            params![scope, conv_id, user_id, kind, content, summary, emb_blob, kw, importance, ts, source_id],
        )?;
        Ok(conn.last_insert_rowid())
    }

    /// 双路检索 + RRF 融合 top8；命中项异步加计 access_count/last_access_ts。
    pub fn recall(
        &self,
        query: &str,
        query_emb: &Embedding,
        conv_id: &str,
    ) -> rusqlite::Result<Vec<MemoryHit>> {
        let conn = self.db.lock();
        let ts = now_ms();
        // 向量路：active 记忆全部算 cos（容量 5k 可承受；更大容量再换 ANN）
        let mut stmt = conn.prepare(
            "SELECT id, content, summary, kind, importance, access_count, created_ts, last_access_ts, embedding
             FROM memories WHERE status='active' AND (scope='global' OR conv_id=?1) LIMIT 20000",
        )?;
        let rows: Vec<MemRow> = stmt
            .query_map(params![conv_id], |r| {
                Ok(MemRow {
                    id: r.get(0)?,
                    content: r.get(1)?,
                    summary: r.get(2)?,
                    kind: r.get(3)?,
                    importance: r.get(4)?,
                    access_count: r.get(5)?,
                    created_ts: r.get(6)?,
                    last_access_ts: r.get(7)?,
                    embedding: r.get(8)?,
                })
            })?
            .collect::<Result<_, _>>()?;

        let mut vec_scored: Vec<(i64, f32)> = Vec::new();
        for m in &rows {
            let Some(blob) = &m.embedding else { continue };
            let v: Vec<f32> = blob
                .as_chunks::<4>()
                .0
                .iter()
                .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]]))
                .collect();
            if v.len() != query_emb.vec.len() {
                continue; // 维度不匹配：跳过（后台重建任务负责重嵌）
            }
            let cos = crate::context::embedder::cosine(&query_emb.vec, &v);
            let recency = (-(m.last_access_ts.max(m.created_ts) as f64 - ts as f64).abs()
                / (72.0 * 3600.0 * 1000.0))
                .exp() as f32;
            let freq = (m.access_count as f32 / (m.access_count as f32 + 8.0)).min(1.0);
            let s = 0.45 * cos + 0.15 * m.importance + 0.10 * freq + 0.05 * recency;
            vec_scored.push((m.id, s));
        }
        vec_scored.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap());
        vec_scored.truncate(TOP_N_PER_PATH);

        // BM25 路：FTS5 trigram
        let kw = keywords(query);
        let mut fts_scored: Vec<(i64, f32)> = Vec::new();
        if !kw.is_empty() {
            let mut stmt = conn.prepare(
                "SELECT rowid, bm25(memories_fts) FROM memories_fts
                 WHERE memories_fts MATCH ?1 AND rowid IN (SELECT id FROM memories WHERE status='active')
                 ORDER BY bm25(memories_fts) LIMIT ?2",
            )?;
            let it = stmt.query_map(params![kw, TOP_N_PER_PATH as i64], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, f64>(1)? as f32))
            })?;
            for row in it {
                fts_scored.push(row?);
            }
        }

        // RRF 融合：score = Σ 1/(60+rank)，rank 从 1 起
        let mut fused: std::collections::HashMap<i64, f32> = std::collections::HashMap::new();
        for (rank, (id, _)) in vec_scored.iter().enumerate() {
            *fused.entry(*id).or_default() += 1.0 / (RRF_K + rank as f32 + 1.0);
        }
        for (rank, (id, _)) in fts_scored.iter().enumerate() {
            *fused.entry(*id).or_default() += 1.0 / (RRF_K + rank as f32 + 1.0);
        }
        let mut fused: Vec<(i64, f32)> = fused.into_iter().collect();
        fused.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap());
        fused.truncate(TOP_K_FUSED);

        let mut hits = Vec::new();
        for (id, score) in fused {
            let Some(m) = rows.iter().find(|m| m.id == id) else {
                continue;
            };
            hits.push(MemoryHit {
                id: m.id,
                content: m.content.clone(),
                summary: m.summary.clone(),
                kind: m.kind.clone(),
                score,
            });
        }
        for h in &hits {
            conn.execute(
                "UPDATE memories SET access_count=access_count+1, last_access_ts=?1 WHERE id=?2",
                params![ts, h.id],
            )?;
        }
        Ok(hits)
    }

    /// 遗忘扫描：遗忘分 = 0.4*recency + 0.3*freq + 0.3*importance − stale惩罚；<0.25 → archived；
    /// archived 超 30 天 → forgotten。全程写 audit（memory_forget），可用 audit 回滚（memory_restore）。
    pub fn sweep_forget(
        &self,
        half_life_hours: f64,
        cap: usize,
    ) -> rusqlite::Result<(usize, usize)> {
        let conn = self.db.lock();
        let ts = now_ms();
        let half_ms = half_life_hours * 3600.0 * 1000.0;
        let mut archived = 0usize;

        let mut stmt = conn.prepare(
            "SELECT id, importance, access_count, created_ts, last_access_ts FROM memories WHERE status='active'",
        )?;
        let rows: Vec<(i64, f32, i64, i64, i64)> = stmt
            .query_map([], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
            })?
            .collect::<Result<_, _>>()?;
        let mut scored: Vec<(i64, f32)> = rows
            .iter()
            .map(|(id, imp, acc, created, last)| {
                let age_ms = (ts - last.max(created)) as f64;
                let recency = (-(age_ms / half_ms).ln_1p() / 2.0f64.ln()).max(0.0) as f32;
                let freq = (*acc as f32 / (*acc as f32 + 8.0)).min(1.0);
                let stale = if (ts - last.max(created)) > STALE_DAYS * 86_400_000 {
                    STALE_PENALTY
                } else {
                    0.0
                };
                (
                    *id,
                    (0.4 * recency + 0.3 * freq + 0.3 * imp - stale).max(0.0),
                )
            })
            .collect();
        scored.sort_by(|a, b| a.1.partial_cmp(&b.1).unwrap()); // 分低先遗忘

        let over = scored.len().saturating_sub(cap);
        let to_archive = scored
            .iter()
            .filter(|(_, s)| *s < FORGET_THRESHOLD)
            .map(|(id, _)| *id)
            .collect::<Vec<_>>();
        let mut all: Vec<i64> = to_archive.clone();
        if over > 0 {
            all.extend(scored.iter().take(over).map(|(id, _)| *id));
        }
        all.sort();
        all.dedup();
        for id in all {
            let n = conn.execute(
                "UPDATE memories SET status='archived' WHERE id=?1 AND status='active'",
                params![id],
            )?;
            if n > 0 {
                archived += 1;
                conn.execute(
                    "INSERT INTO audit(ts, trace_id, agent_id, kind, verdict, reason, args_json) VALUES(?1,'sweep','memory','memory_forget','Allow','遗忘评分低于阈值',?2)",
                    params![ts, format!(r#"{{"memory_id":{id}}}"#)],
                )?;
            }
        }
        let cutoff = ts - ARCHIVE_TO_FORGET_DAYS * 86_400_000;
        let forgotten = conn.execute(
            "UPDATE memories SET status='forgotten' WHERE status='archived' AND ts < ?1",
            params![cutoff],
        )?;
        Ok((archived, forgotten))
    }

    /// 审计回滚：按 audit 记录还原被遗忘记忆。
    pub fn restore(&self, memory_id: i64) -> rusqlite::Result<usize> {
        let conn = self.db.lock();
        conn.execute(
            "UPDATE memories SET status='active', last_access_ts=?1 WHERE id=?2",
            params![now_ms(), memory_id],
        )
    }

    /// 经验写入（自进化）
    pub fn add_experience(
        &self,
        task_kind: &str,
        lesson: &str,
        rule: &str,
        success: bool,
        score: f32,
    ) -> rusqlite::Result<()> {
        self.db.lock().execute(
            "INSERT INTO experiences(scope, task_kind, content, lesson, rule, success, score, created_ts)
             VALUES('global',?1,?1,?2,?3,?4,?5,?6)",
            params![task_kind, lesson, rule, success, score, now_ms()],
        )?;
        Ok(())
    }

    /// 经验检索 top-2（规划前注入）
    pub fn top_experiences(&self, limit: usize) -> rusqlite::Result<Vec<(String, String)>> {
        let conn = self.db.lock();
        let mut stmt = conn.prepare(
            "SELECT task_kind, lesson FROM experiences WHERE rule != '' OR score > 0.5 ORDER BY score DESC, created_ts DESC LIMIT ?1",
        )?;
        let it = stmt.query_map(params![limit as i64], |r| Ok((r.get(0)?, r.get(1)?)))?;
        it.collect::<Result<Vec<_>, _>>()
    }
}
