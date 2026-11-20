//! SQLite 知识索引：文档/块双表 + FTS5(trigram) 关键词索引 + BLOB 向量暴力扫描 + RRF 融合。
//! 权限在 SQL 层过滤；软删 + index_version 支持增量更新、回滚与保留策略清理。

use crate::knowledge::chunk::{self, ChunkConfig};
use crate::knowledge::embedder::{EmbedBackend, Embedder, embed_all};
use crate::knowledge::{BoxError, IngestConfig, NormalizedDoc};
use rusqlite::{Connection, params};
use std::collections::HashMap;
use std::sync::Mutex;

pub const SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS kb_documents (
  source_id      TEXT PRIMARY KEY,
  uri            TEXT NOT NULL UNIQUE,
  kind           TEXT NOT NULL,
  fingerprint    TEXT NOT NULL,            -- mtime:nanos | etag:xxx | version:xxx
  content_hash   TEXT NOT NULL,
  title          TEXT NOT NULL DEFAULT '',
  acl_scope      TEXT NOT NULL DEFAULT 'public',
  conversation_id TEXT,
  expires_at     INTEGER,
  index_version  INTEGER NOT NULL DEFAULT 0,
  prev_version   INTEGER,
  deleted_at     INTEGER,
  updated_at     INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS kb_chunks (
  chunk_id       TEXT PRIMARY KEY,         -- "{source_id}:{seq}"
  source_id      TEXT NOT NULL REFERENCES kb_documents(source_id),
  parent_id      TEXT NOT NULL,            -- "{source_id}#sec{n}"（父块=文档节）
  seq            INTEGER NOT NULL,
  text           TEXT NOT NULL,
  char_offset    INTEGER NOT NULL DEFAULT 0,
  token_est      INTEGER NOT NULL DEFAULT 0,
  content_hash   TEXT NOT NULL,
  simhash        INTEGER NOT NULL,
  acl_scope      TEXT NOT NULL,
  conversation_id TEXT,
  expires_at     INTEGER,
  embedding      BLOB,                     -- f32 LE
  embed_model    TEXT NOT NULL,
  index_version  INTEGER NOT NULL,
  deleted_at     INTEGER,
  updated_at     INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_chunks_source ON kb_chunks(source_id) WHERE deleted_at IS NULL;
CREATE INDEX IF NOT EXISTS idx_chunks_acl ON kb_chunks(acl_scope, deleted_at);
CREATE INDEX IF NOT EXISTS idx_chunks_expires ON kb_chunks(expires_at) WHERE deleted_at IS NULL;
CREATE VIRTUAL TABLE IF NOT EXISTS kb_fts USING fts5(
  text, content='kb_chunks', content_rowid='rowid', tokenize='trigram'
);
CREATE TABLE IF NOT EXISTS kb_ops (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  ts INTEGER NOT NULL,
  op TEXT NOT NULL,
  source_id TEXT,
  detail TEXT NOT NULL DEFAULT ''
);
"#;

pub fn now_s() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

pub fn blob_from_vec(v: &[f32]) -> Vec<u8> {
    v.iter().flat_map(|x| x.to_le_bytes()).collect()
}

pub fn f32_vec_from_blob(b: &[u8]) -> Vec<f32> {
    b.as_chunks::<4>()
        .0
        .iter()
        .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect()
}

pub fn cosine(a: &[f32], b: &[f32]) -> f32 {
    if a.len() != b.len() || a.is_empty() {
        return 0.0;
    }
    let (mut dot, mut na, mut nb) = (0.0f32, 0.0f32, 0.0f32);
    for i in 0..a.len() {
        dot += a[i] * b[i];
        na += a[i] * a[i];
        nb += b[i] * b[i];
    }
    if na > 0.0 && nb > 0.0 {
        dot / (na.sqrt() * nb.sqrt())
    } else {
        0.0
    }
}

#[derive(Debug, Clone)]
pub struct DocMeta {
    pub source_id: String,
    pub uri: String,
    pub kind: String,        // md|txt|html|csv|attachment
    pub fingerprint: String, // mtime:nanos | etag:xxx
}

#[derive(Debug, Clone, PartialEq)]
pub enum IngestAction {
    Inserted,
    Updated,
    Unchanged,
    SkippedDirty,
    SkippedDuplicate,
}

#[derive(Debug, Clone)]
pub struct IngestReport {
    pub source_id: String,
    pub action: IngestAction,
    pub chunks: usize,
    pub index_version: i64,
    pub reason: String,
}

#[derive(Debug, Default)]
pub struct ScanReport {
    pub total: usize,
    pub inserted: usize,
    pub updated: usize,
    pub unchanged: usize,
    pub skipped: usize,
    pub errors: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct Hit {
    pub chunk_id: String,
    pub source_id: String,
    pub parent_id: String,
    pub text: String,
    pub score: f32,
    pub vec_rank: Option<usize>,
    pub fts_rank: Option<usize>,
}

struct DocState {
    fingerprint: String,
    content_hash: String,
    index_version: i64,
}

pub struct KbStore {
    conn: Mutex<Connection>,
    pub cfg: IngestConfig,
    pub backend: EmbedBackend,
    /// 向量暴力扫描行数上限，防全表拉爆（超限应迁移 sqlite-vec / 外置库）。
    pub vec_scan_limit: i64,
}

impl KbStore {
    pub fn open(path: &str, backend: EmbedBackend, cfg: IngestConfig) -> rusqlite::Result<Self> {
        let conn = Connection::open(path)?;
        conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL;")?;
        conn.execute_batch(SCHEMA_SQL)?;
        Ok(Self {
            conn: Mutex::new(conn),
            cfg,
            backend,
            vec_scan_limit: 200_000,
        })
    }

    pub fn open_in_memory(backend: EmbedBackend, cfg: IngestConfig) -> rusqlite::Result<Self> {
        let conn = Connection::open_in_memory()?;
        conn.execute_batch(SCHEMA_SQL)?;
        Ok(Self {
            conn: Mutex::new(conn),
            cfg,
            backend,
            vec_scan_limit: 200_000,
        })
    }

    fn audit(
        tx: &Connection,
        op: &str,
        source_id: Option<&str>,
        detail: &str,
    ) -> rusqlite::Result<()> {
        tx.execute(
            "INSERT INTO kb_ops (ts, op, source_id, detail) VALUES (?1, ?2, ?3, ?4)",
            params![now_s(), op, source_id, detail],
        )?;
        Ok(())
    }

    fn get_doc_state(&self, source_id: &str) -> rusqlite::Result<Option<DocState>> {
        let conn = self.conn.lock().unwrap();
        let res = conn.query_row(
            "SELECT fingerprint, content_hash, index_version FROM kb_documents
             WHERE source_id = ?1 AND deleted_at IS NULL",
            params![source_id],
            |r| {
                Ok(DocState {
                    fingerprint: r.get(0)?,
                    content_hash: r.get(1)?,
                    index_version: r.get(2)?,
                })
            },
        );
        match res {
            Ok(s) => Ok(Some(s)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(e),
        }
    }

    fn hash_exists_elsewhere(&self, hash: &str, source_id: &str) -> rusqlite::Result<bool> {
        let conn = self.conn.lock().unwrap();
        let n: i64 = conn.query_row(
            "SELECT COUNT(*) FROM kb_documents
             WHERE content_hash = ?1 AND source_id != ?2 AND deleted_at IS NULL",
            params![hash, source_id],
            |r| r.get(0),
        )?;
        Ok(n > 0)
    }

    /// 单文档摄入：质量闸门 → 文档指纹比对 → 内容哈希去重 → 切分 → 嵌入 → 事务写入（旧版本软删 + FTS 同步 + 审计）。
    pub async fn ingest_document(
        &self,
        doc: &NormalizedDoc,
        meta: &DocMeta,
    ) -> Result<IngestReport, BoxError> {
        let text = chunk::normalize_text(&doc.text);
        if text.chars().count() < self.cfg.min_text_chars {
            return Ok(IngestReport {
                source_id: doc.source_id.clone(),
                action: IngestAction::SkippedDirty,
                chunks: 0,
                index_version: 0,
                reason: format!("text shorter than {} chars", self.cfg.min_text_chars),
            });
        }
        let hash = chunk::content_hash(&text);
        let state = self.get_doc_state(&doc.source_id)?;
        if let Some(st) = &state
            && st.fingerprint == meta.fingerprint
            && st.content_hash == hash
        {
            return Ok(IngestReport {
                source_id: doc.source_id.clone(),
                action: IngestAction::Unchanged,
                chunks: 0,
                index_version: st.index_version,
                reason: "fingerprint and hash unchanged".into(),
            });
        }
        if self.hash_exists_elsewhere(&hash, &doc.source_id)? {
            return Ok(IngestReport {
                source_id: doc.source_id.clone(),
                action: IngestAction::SkippedDuplicate,
                chunks: 0,
                index_version: 0,
                reason: "exact duplicate content under another source_id".into(),
            });
        }

        let cfg = ChunkConfig {
            max_chars: self.cfg.max_chunk_chars,
            overlap_chars: self.cfg.overlap_chars,
        };
        let chunks = chunk::chunk_document(&text, &cfg, &doc.source_id);
        let texts: Vec<String> = chunks.iter().map(|c| c.text.clone()).collect();
        let vecs = embed_all(&self.backend, &texts).await?;
        let embed_model = self.backend.model_name().to_string();
        let now = now_s();

        let conn = self.conn.lock().unwrap();
        let tx = conn.unchecked_transaction()?;
        let new_version = state.as_ref().map(|s| s.index_version + 1).unwrap_or(1);

        // 1) 旧版本软删 + FTS 同步移除
        if state.is_some() {
            let old: Vec<(i64, String)> = {
                let mut st = tx.prepare(
                    "SELECT rowid, text FROM kb_chunks
                     WHERE source_id = ?1 AND deleted_at IS NULL",
                )?;
                let rows = st.query_map(params![doc.source_id], |r| Ok((r.get(0)?, r.get(1)?)))?;
                rows.collect::<rusqlite::Result<Vec<_>>>()?
            };
            for (rid, text) in &old {
                tx.execute(
                    "INSERT INTO kb_fts(kb_fts, rowid, text) VALUES('delete', ?1, ?2)",
                    params![rid, text],
                )?;
            }
            tx.execute(
                "UPDATE kb_chunks SET deleted_at = ?2, updated_at = ?2
                 WHERE source_id = ?1 AND deleted_at IS NULL",
                params![doc.source_id, now],
            )?;
        }

        // 2) 文档行 upsert
        tx.execute(
            "INSERT INTO kb_documents
               (source_id, uri, kind, fingerprint, content_hash, title, acl_scope,
                conversation_id, expires_at, index_version, prev_version, deleted_at, updated_at)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,NULL,?12)
             ON CONFLICT(source_id) DO UPDATE SET
               uri=?2, kind=?3, fingerprint=?4, content_hash=?5, title=?6, acl_scope=?7,
               conversation_id=?8, expires_at=?9, index_version=?10, prev_version=?11,
               deleted_at=NULL, updated_at=?12",
            params![
                doc.source_id,
                doc.source_id,
                meta.kind,
                meta.fingerprint,
                hash,
                doc.title,
                doc.acl_scope,
                doc.conversation_id,
                doc.expires_at,
                new_version,
                state.as_ref().map(|s| s.index_version),
                now
            ],
        )?;

        // 3) 块写入：同文档近重复 SimHash 过滤 + FTS 同步插入
        let mut kept = 0usize;
        let mut kept_sim: Vec<u64> = Vec::new();
        for (c, v) in chunks.iter().zip(vecs.iter()) {
            let sh = chunk::simhash64(&c.text);
            if kept_sim
                .iter()
                .any(|&k| chunk::hamming(k, sh) <= self.cfg.simhash_near_threshold)
            {
                continue; // 块级近重复：跳过
            }
            let chunk_id = format!("{}:v{}:{}", doc.source_id, new_version, c.seq);
            let emb = blob_from_vec(v);
            tx.execute(
                "INSERT INTO kb_chunks
                   (chunk_id, source_id, parent_id, seq, text, char_offset, token_est,
                    content_hash, simhash, acl_scope, conversation_id, expires_at,
                    embedding, embed_model, index_version, deleted_at, updated_at)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,NULL,?16)
                 ON CONFLICT(chunk_id) DO UPDATE SET
                   text=?5, char_offset=?6, token_est=?7, content_hash=?8, simhash=?9,
                   acl_scope=?10, conversation_id=?11, expires_at=?12, embedding=?13,
                   embed_model=?14, index_version=?15, deleted_at=NULL, updated_at=?16",
                params![
                    chunk_id,
                    doc.source_id,
                    c.parent_id,
                    c.seq as i64,
                    c.text,
                    c.char_offset as i64,
                    c.text.chars().count() as i64 / 2, // token_est：中文按字符数/2 估算
                    chunk::content_hash(&c.text),
                    sh as i64,
                    doc.acl_scope,
                    doc.conversation_id,
                    doc.expires_at,
                    emb,
                    embed_model,
                    new_version,
                    now
                ],
            )?;
            let rid = tx.last_insert_rowid();
            tx.execute(
                "INSERT INTO kb_fts(rowid, text) VALUES (?1, ?2)",
                params![rid, c.text],
            )?;
            kept_sim.push(sh);
            kept += 1;
        }

        let action = if state.is_some() {
            IngestAction::Updated
        } else {
            IngestAction::Inserted
        };
        let op = if action == IngestAction::Inserted {
            "ingest.insert"
        } else {
            "ingest.update"
        };
        Self::audit(
            &tx,
            op,
            Some(&doc.source_id),
            &format!(
                "version={} chunks={} model={}",
                new_version, kept, embed_model
            ),
        )?;
        tx.commit()?;
        Ok(IngestReport {
            source_id: doc.source_id.clone(),
            action,
            chunks: kept,
            index_version: new_version,
            reason: String::new(),
        })
    }

    /// 目录增量扫描：递归 [SOURCE_DIR]，按扩展名过滤，fingerprint=mtime 纳秒，变更才重建。
    pub async fn incremental_scan_dir(
        &self,
        root: &str,
        exts: &[&str],
    ) -> Result<ScanReport, BoxError> {
        let mut report = ScanReport::default();
        let mut stack = vec![std::path::PathBuf::from(root)];
        while let Some(dir) = stack.pop() {
            let rd = match std::fs::read_dir(&dir) {
                Ok(r) => r,
                Err(e) => {
                    report
                        .errors
                        .push(format!("read_dir {}: {}", dir.display(), e));
                    continue;
                }
            };
            for ent in rd.flatten() {
                let p = ent.path();
                if p.is_dir() {
                    stack.push(p);
                    continue;
                }
                report.total += 1;
                let ext = p
                    .extension()
                    .and_then(|e| e.to_str())
                    .unwrap_or("")
                    .to_lowercase();
                if !exts.is_empty() && !exts.iter().any(|x| x.eq_ignore_ascii_case(&ext)) {
                    report.skipped += 1;
                    continue;
                }
                let fp = match std::fs::metadata(&p).ok().and_then(|m| {
                    m.modified()
                        .ok()
                        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                }) {
                    Some(d) => format!("mtime:{}", d.as_nanos()),
                    None => {
                        report.errors.push(format!("no mtime: {}", p.display()));
                        continue;
                    }
                };
                let bytes = match std::fs::read(&p) {
                    Ok(b) => b,
                    Err(e) => {
                        report.errors.push(format!("read {}: {}", p.display(), e));
                        continue;
                    }
                };
                let uri = p.to_string_lossy().to_string();
                let title = p
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("")
                    .to_string();
                let text = String::from_utf8_lossy(&bytes).to_string();
                let doc = NormalizedDoc {
                    source_id: uri.clone(),
                    title,
                    text,
                    acl_scope: "internal".into(),
                    conversation_id: None,
                    expires_at: None,
                };
                let meta = DocMeta {
                    source_id: uri.clone(),
                    uri: uri.clone(),
                    kind: ext.clone(),
                    fingerprint: fp,
                };
                match self.ingest_document(&doc, &meta).await {
                    Ok(rep) => match rep.action {
                        IngestAction::Inserted => report.inserted += 1,
                        IngestAction::Updated => report.updated += 1,
                        IngestAction::Unchanged => report.unchanged += 1,
                        _ => report.skipped += 1,
                    },
                    Err(e) => report.errors.push(format!("{}: {}", uri, e)),
                }
            }
        }
        Ok(report)
    }

    /// 混合检索：FTS5(trigram) 关键词路 + 向量暴力扫描路，RRF 融合（w_vec=0.6, w_fts=0.4, k=60）。
    /// 权限在两条腿的 SQL WHERE 中过滤（数据层过滤）。
    pub async fn search(&self, query: &str, acl: &str, k: usize) -> Result<Vec<Hit>, BoxError> {
        let qtext = chunk::normalize_text(query);
        let fts_limit = (k * 8).max(64);

        // FTS 腿
        let mut fts_hits: Vec<(String, String, String, String)> = Vec::new();
        if qtext.chars().count() >= 3 {
            let conn = self.conn.lock().unwrap();
            let mut st = conn.prepare(
                "SELECT c.chunk_id, c.source_id, c.parent_id, c.text
                 FROM kb_fts f JOIN kb_chunks c ON c.rowid = f.rowid
                 WHERE kb_fts MATCH ?1 AND c.deleted_at IS NULL AND c.acl_scope = ?2
                 LIMIT ?3",
            )?;
            let q = qtext.replace('"', " ");
            let rows = st.query_map(params![q, acl, fts_limit as i64], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                ))
            })?;
            for row in rows {
                fts_hits.push(row?);
            }
        }

        // 向量腿
        let qv = embed_all(&self.backend, std::slice::from_ref(&qtext))
            .await?
            .pop()
            .ok_or("no query embedding")?;
        let mut vec_hits: Vec<(String, String, String, String, f32)> = Vec::new();
        {
            let conn = self.conn.lock().unwrap();
            let mut st = conn.prepare(
                "SELECT chunk_id, source_id, parent_id, text, embedding
                 FROM kb_chunks
                 WHERE deleted_at IS NULL AND acl_scope = ?1 AND embedding IS NOT NULL
                 LIMIT ?2",
            )?;
            let mut rows = st.query(params![acl, self.vec_scan_limit])?;
            while let Some(r) = rows.next()? {
                let emb: Option<Vec<u8>> = r.get(4)?;
                if let Some(b) = emb {
                    let v = f32_vec_from_blob(&b);
                    let s = cosine(&qv, &v);
                    vec_hits.push((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, s));
                }
            }
        }
        vec_hits.sort_by(|a, b| b.4.partial_cmp(&a.4).unwrap_or(std::cmp::Ordering::Equal));
        vec_hits.truncate(fts_limit);

        // RRF 融合
        struct Acc {
            source_id: String,
            parent_id: String,
            text: String,
            vec_rank: Option<usize>,
            fts_rank: Option<usize>,
        }
        let mut acc: HashMap<String, Acc> = HashMap::new();
        for (i, (cid, src, par, text)) in fts_hits.into_iter().enumerate() {
            let e = acc.entry(cid.clone()).or_insert(Acc {
                source_id: src,
                parent_id: par,
                text,
                vec_rank: None,
                fts_rank: None,
            });
            e.fts_rank = Some(i);
        }
        for (i, (cid, src, par, text, _s)) in vec_hits.into_iter().enumerate() {
            let e = acc.entry(cid.clone()).or_insert(Acc {
                source_id: src,
                parent_id: par,
                text,
                vec_rank: None,
                fts_rank: None,
            });
            e.vec_rank = Some(i);
        }
        const RRF_K: f32 = 60.0;
        let mut hits: Vec<Hit> = acc
            .into_iter()
            .map(|(cid, e)| {
                let s_vec = e.vec_rank.map(|r| 0.6 / (RRF_K + r as f32)).unwrap_or(0.0);
                let s_fts = e.fts_rank.map(|r| 0.4 / (RRF_K + r as f32)).unwrap_or(0.0);
                Hit {
                    chunk_id: cid,
                    source_id: e.source_id,
                    parent_id: e.parent_id,
                    text: e.text,
                    score: s_vec + s_fts,
                    vec_rank: e.vec_rank,
                    fts_rank: e.fts_rank,
                }
            })
            .collect();
        hits.sort_by(|a, b| {
            b.score
                .partial_cmp(&a.score)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        hits.truncate(k);
        Ok(hits)
    }

    /// 软删整个文档（含 FTS 同步与审计）。
    pub fn soft_delete_document(&self, source_id: &str, reason: &str) -> rusqlite::Result<usize> {
        let now = now_s();
        let conn = self.conn.lock().unwrap();
        let tx = conn.unchecked_transaction()?;
        let old: Vec<(i64, String)> = {
            let mut st = tx.prepare(
                "SELECT rowid, text FROM kb_chunks WHERE source_id = ?1 AND deleted_at IS NULL",
            )?;
            let rows = st.query_map(params![source_id], |r| Ok((r.get(0)?, r.get(1)?)))?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };
        for (rid, text) in &old {
            tx.execute(
                "INSERT INTO kb_fts(kb_fts, rowid, text) VALUES('delete', ?1, ?2)",
                params![rid, text],
            )?;
        }
        let n = tx.execute(
            "UPDATE kb_chunks SET deleted_at = ?2, updated_at = ?2
             WHERE source_id = ?1 AND deleted_at IS NULL",
            params![source_id, now],
        )?;
        tx.execute(
            "UPDATE kb_documents SET deleted_at = ?2, updated_at = ?2
             WHERE source_id = ?1",
            params![source_id, now],
        )?;
        Self::audit(&tx, "soft_delete", Some(source_id), reason)?;
        tx.commit()?;
        Ok(n)
    }

    /// 会话知识保留策略：到期软删（IM 附件/会话知识必须带 expires_at）。
    pub fn sweep_expired(&self, now: i64) -> rusqlite::Result<(usize, usize)> {
        let conn = self.conn.lock().unwrap();
        let tx = conn.unchecked_transaction()?;
        let old: Vec<(i64, String)> = {
            let mut st = tx.prepare(
                "SELECT rowid, text FROM kb_chunks
                 WHERE deleted_at IS NULL AND expires_at IS NOT NULL AND expires_at < ?1",
            )?;
            let rows = st.query_map(params![now], |r| Ok((r.get(0)?, r.get(1)?)))?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };
        for (rid, text) in &old {
            tx.execute(
                "INSERT INTO kb_fts(kb_fts, rowid, text) VALUES('delete', ?1, ?2)",
                params![rid, text],
            )?;
        }
        let n_chunks = tx.execute(
            "UPDATE kb_chunks SET deleted_at = ?2, updated_at = ?2
             WHERE deleted_at IS NULL AND expires_at IS NOT NULL AND expires_at < ?1",
            params![now, now],
        )?;
        let n_docs = tx.execute(
            "UPDATE kb_documents SET deleted_at = ?2, updated_at = ?2
             WHERE deleted_at IS NULL AND expires_at IS NOT NULL AND expires_at < ?1",
            params![now, now],
        )?;
        if n_chunks + n_docs > 0 {
            Self::audit(
                &tx,
                "sweep_expired",
                None,
                &format!("chunks={} docs={}", n_chunks, n_docs),
            )?;
        }
        tx.commit()?;
        Ok((n_chunks, n_docs))
    }

    /// 重建回滚：把文档回退到 to_version 的块集合（软删当前版、复活历史版、FTS 同步）。
    pub fn rollback_document(&self, source_id: &str, to_version: i64) -> rusqlite::Result<usize> {
        let now = now_s();
        let conn = self.conn.lock().unwrap();
        let tx = conn.unchecked_transaction()?;
        // 软删当前版本
        let cur: Vec<(i64, String)> = {
            let mut st = tx.prepare(
                "SELECT rowid, text FROM kb_chunks WHERE source_id = ?1 AND deleted_at IS NULL",
            )?;
            let rows = st.query_map(params![source_id], |r| Ok((r.get(0)?, r.get(1)?)))?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };
        for (rid, text) in &cur {
            tx.execute(
                "INSERT INTO kb_fts(kb_fts, rowid, text) VALUES('delete', ?1, ?2)",
                params![rid, text],
            )?;
        }
        tx.execute(
            "UPDATE kb_chunks SET deleted_at = ?2, updated_at = ?2
             WHERE source_id = ?1 AND deleted_at IS NULL",
            params![source_id, now],
        )?;
        // 复活目标版本
        let target: Vec<(i64, String)> = {
            let mut st = tx.prepare(
                "SELECT rowid, text FROM kb_chunks
                 WHERE source_id = ?1 AND index_version = ?2 AND deleted_at IS NOT NULL",
            )?;
            let rows = st.query_map(params![source_id, to_version], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };
        for (rid, text) in &target {
            tx.execute(
                "UPDATE kb_chunks SET deleted_at = NULL, updated_at = ?2 WHERE rowid = ?1",
                params![rid, now],
            )?;
            tx.execute(
                "INSERT INTO kb_fts(rowid, text) VALUES (?1, ?2)",
                params![rid, text],
            )?;
        }
        tx.execute(
            "UPDATE kb_documents SET index_version = ?2, prev_version = NULL, updated_at = ?3
             WHERE source_id = ?1",
            params![source_id, to_version, now],
        )?;
        Self::audit(
            &tx,
            "rollback",
            Some(source_id),
            &format!("to_version={} chunks={}", to_version, target.len()),
        )?;
        tx.commit()?;
        Ok(target.len())
    }

    /// 历史版本压实：硬删 keep 个最新版本之外的软删块（控制库体积）。
    pub fn purge_old_versions(&self, source_id: &str, keep: usize) -> rusqlite::Result<usize> {
        let conn = self.conn.lock().unwrap();
        let cur: i64 = conn.query_row(
            "SELECT index_version FROM kb_documents WHERE source_id = ?1",
            params![source_id],
            |r| r.get(0),
        )?;
        let floor = cur - keep as i64;
        let old: Vec<(i64, String)> = {
            let mut st = conn.prepare(
                "SELECT rowid, text FROM kb_chunks
                 WHERE source_id = ?1 AND deleted_at IS NOT NULL AND index_version <= ?2",
            )?;
            let rows = st.query_map(params![source_id, floor], |r| Ok((r.get(0)?, r.get(1)?)))?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };
        for (rid, text) in &old {
            conn.execute(
                "INSERT INTO kb_fts(kb_fts, rowid, text) VALUES('delete', ?1, ?2)",
                params![rid, text],
            )?;
        }
        conn.execute(
            "DELETE FROM kb_chunks WHERE source_id = ?1 AND deleted_at IS NOT NULL AND index_version <= ?2",
            params![source_id, floor],
        )
    }

    /// 验证用计数：存活文档数与块数。
    pub fn counts(&self) -> rusqlite::Result<(i64, i64)> {
        let conn = self.conn.lock().unwrap();
        let docs: i64 = conn.query_row(
            "SELECT COUNT(*) FROM kb_documents WHERE deleted_at IS NULL",
            [],
            |r| r.get(0),
        )?;
        let chunks: i64 = conn.query_row(
            "SELECT COUNT(*) FROM kb_chunks WHERE deleted_at IS NULL",
            [],
            |r| r.get(0),
        )?;
        Ok((docs, chunks))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::knowledge::embedder::{EmbedBackend, FeatureHashEmbedder};

    #[tokio::test]
    async fn ingest_increment_search_rollback_roundtrip() {
        let store = KbStore::open_in_memory(
            EmbedBackend::Hash(FeatureHashEmbedder::new(256)),
            IngestConfig::default(),
        )
        .unwrap();
        let body = "机器人记忆系统支持向量检索与关键词检索混合排序。\n".repeat(40);
        let doc = NormalizedDoc {
            source_id: "d1".into(),
            title: "记忆系统".into(),
            text: format!("# 记忆系统\n{}", body),
            acl_scope: "internal".into(),
            conversation_id: None,
            expires_at: None,
        };
        let meta = DocMeta {
            source_id: "d1".into(),
            uri: "d1.md".into(),
            kind: "md".into(),
            fingerprint: "mtime:1".into(),
        };
        let rep = store.ingest_document(&doc, &meta).await.unwrap();
        assert_eq!(rep.action, IngestAction::Inserted);
        assert!(rep.chunks > 0);
        let (docs, chunks) = store.counts().unwrap();
        assert_eq!(docs, 1);
        assert!(chunks > 0);

        // 指纹未变 → Unchanged
        let rep2 = store.ingest_document(&doc, &meta).await.unwrap();
        assert_eq!(rep2.action, IngestAction::Unchanged);

        // 内容变化 → Updated，旧版本软删
        let mut doc2 = doc.clone();
        doc2.text = format!(
            "# 记忆系统 v2\n{}",
            "遗忘机制基于时间衰减访问频率与重要性评分淘汰。\n".repeat(40)
        );
        let meta2 = DocMeta {
            fingerprint: "mtime:2".into(),
            ..meta.clone()
        };
        let rep3 = store.ingest_document(&doc2, &meta2).await.unwrap();
        assert_eq!(rep3.action, IngestAction::Updated);
        assert_eq!(rep3.index_version, 2);

        // 混合检索命中
        let hits = store
            .search("记忆系统 向量检索", "internal", 5)
            .await
            .unwrap();
        assert!(!hits.is_empty(), "hybrid search should return hits");
        assert!(hits.iter().any(|h| h.vec_rank.is_some()));

        // ACL 隔离：别的 scope 查不到
        let hits_other = store.search("记忆系统", "user:alice", 5).await.unwrap();
        assert!(hits_other.is_empty());

        // 回滚到 v1 后检索仍可命中旧内容
        let n = store.rollback_document("d1", 1).unwrap();
        assert!(n > 0);
        let hits_v1 = store
            .search("向量检索与关键词检索", "internal", 5)
            .await
            .unwrap();
        assert!(!hits_v1.is_empty());

        // 软删后检索为空
        store.soft_delete_document("d1", "test").unwrap();
        let hits_del = store.search("向量检索", "internal", 5).await.unwrap();
        assert!(hits_del.is_empty());

        // 到期清扫：带 expires_at 的文档被清
        let mut doc3 = doc2.clone();
        doc3.source_id = "d3".into();
        doc3.expires_at = Some(1); // 已过期
        let meta3 = DocMeta {
            source_id: "d3".into(),
            uri: "d3.md".into(),
            kind: "md".into(),
            fingerprint: "mtime:3".into(),
        };
        store.ingest_document(&doc3, &meta3).await.unwrap();
        let (c, d) = store.sweep_expired(now_s() + 10).unwrap();
        assert!(c + d >= 1);
    }

    #[tokio::test]
    async fn incremental_scan_dir_works() {
        let dir = std::env::temp_dir().join(format!("kb_scan_{}_{}", std::process::id(), now_s()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.md"), "知识库增量扫描测试文档。".repeat(30)).unwrap();
        std::fs::write(dir.join("b.bin"), [0u8, 1, 2]).unwrap();
        let store = KbStore::open_in_memory(
            EmbedBackend::Hash(FeatureHashEmbedder::new(256)),
            IngestConfig::default(),
        )
        .unwrap();
        let rep = store
            .incremental_scan_dir(dir.to_str().unwrap(), &["md", "txt"])
            .await
            .unwrap();
        assert_eq!(rep.inserted, 1);
        let rep2 = store
            .incremental_scan_dir(dir.to_str().unwrap(), &["md", "txt"])
            .await
            .unwrap();
        assert_eq!(rep2.unchanged, 1);
        std::fs::remove_dir_all(&dir).ok();
    }
}
