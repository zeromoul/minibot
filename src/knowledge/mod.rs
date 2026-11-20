//! minibot 知识库子系统：摄入 → 清洗去重 → 切分 → 索引（SQLite FTS5 + 向量）→ 混合检索 → 增量与保留策略。
//! 设计文档见 docs/knowledge-engineering.md。所有检索在 SQL 层做权限过滤（acl_scope / conversation_id / expires_at），
//! 软删（deleted_at）不参与检索；index_version 支持重建回滚。

pub mod chunk;
pub mod embedder;
pub mod index;

use serde::{Deserialize, Serialize};

pub type BoxError = Box<dyn std::error::Error + Send + Sync>;

/// 解析前的原始载荷（本地文件 / URL 抓取 / IM 附件统一形态）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RawDoc {
    pub uri: String,
    pub kind: String, // md | txt | html | csv | attachment
    pub bytes: Vec<u8>,
}

/// 清洗后的规范化文档，切分与入库的输入。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NormalizedDoc {
    pub source_id: String, // 稳定 id，通常为 uri
    pub title: String,
    pub text: String,
    pub acl_scope: String, // "public" | "group:<gid>" | "user:<uid>" | "internal"
    pub conversation_id: Option<String>,
    pub expires_at: Option<i64>, // unix 秒；None = 永久（IM 会话附件必须设置）
}

/// 摄入配置。
#[derive(Debug, Clone)]
pub struct IngestConfig {
    pub max_chunk_chars: usize,      // 切分上限（字符，中文为主）
    pub overlap_chars: usize,        // 滑窗重叠
    pub embed_dim: usize,            // 向量维度
    pub min_text_chars: usize,       // 质量闸门：低于此长度视为脏数据跳过
    pub simhash_near_threshold: u32, // 块级近重复 SimHash 汉明距离阈值
}

impl Default for IngestConfig {
    fn default() -> Self {
        Self {
            max_chunk_chars: 1200,
            overlap_chars: 150,
            embed_dim: 512,
            min_text_chars: 20,
            simhash_near_threshold: 3,
        }
    }
}
