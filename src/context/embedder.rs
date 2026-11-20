//! Embedder trait + 两个实现（task-3）：
//! - HttpEmbedder：OpenAI 兼容 POST {api_base}/embeddings
//! - HashEmbedder：fnv1a 256 维词袋 L2 归一化（离线兜底，零依赖）
use crate::config::LlmCfg;
use std::collections::HashMap;

pub const HASH_DIM: usize = 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EmbeddingSource {
    Http,
    Hash,
}

#[derive(Debug, Clone)]
pub struct Embedding {
    pub vec: Vec<f32>,
    pub source: EmbeddingSource,
}

pub struct HttpEmbedder {
    http: reqwest::Client,
    api_base: String,
    api_key: String,
    model: String,
}

pub struct HashEmbedder;

pub enum Embedder {
    Http(HttpEmbedder),
    Hash(HashEmbedder),
}

impl Embedder {
    pub fn from_cfg(cfg: &LlmCfg) -> Self {
        if cfg.embed_model.is_empty() {
            return Embedder::Hash(HashEmbedder);
        }
        // 嵌入服务可以与 LLM 不同供应商：embed_api_base/embed_api_key 缺省回落主配置
        let base = if cfg.embed_api_base.is_empty() {
            &cfg.api_base
        } else {
            &cfg.embed_api_base
        };
        if base.is_empty() {
            return Embedder::Hash(HashEmbedder);
        }
        let key = if cfg.embed_api_key.is_empty() {
            &cfg.api_key
        } else {
            &cfg.embed_api_key
        };
        Embedder::Http(HttpEmbedder {
            http: reqwest::Client::new(),
            api_base: base.trim_end_matches('/').to_string(),
            api_key: key.clone(),
            model: cfg.embed_model.clone(),
        })
    }

    pub async fn embed(&self, text: &str) -> Result<Embedding, String> {
        match self {
            Embedder::Http(h) => {
                let resp = h
                    .http
                    .post(format!("{}/embeddings", h.api_base))
                    .bearer_auth(&h.api_key)
                    .json(&serde_json::json!({ "model": h.model, "input": text }))
                    .send()
                    .await
                    .map_err(|e| format!("embeddings 请求失败: {e}"))?;
                let v: serde_json::Value = resp
                    .json()
                    .await
                    .map_err(|e| format!("embeddings 解析失败: {e}"))?;
                let arr = v["data"][0]["embedding"]
                    .as_array()
                    .ok_or_else(|| "embeddings 返回缺少 embedding 字段".to_string())?;
                Ok(Embedding {
                    vec: arr
                        .iter()
                        .filter_map(|x| x.as_f64().map(|f| f as f32))
                        .collect(),
                    source: EmbeddingSource::Http,
                })
            }
            Embedder::Hash(_) => Ok(Embedding {
                vec: HashEmbedder::embed_hash(text),
                source: EmbeddingSource::Hash,
            }),
        }
    }
}

impl HashEmbedder {
    /// fnv1a 256 维：滑动 bigram（对中文友好），计数后 L2 归一化。
    pub fn embed_hash(text: &str) -> Vec<f32> {
        let mut bag = [0f32; HASH_DIM];
        let chars: Vec<char> = text.chars().collect();
        let push = |s: &str, bag: &mut [f32; HASH_DIM]| {
            let h = fnv1a(s.as_bytes());
            bag[(h as usize) % HASH_DIM] += 1.0;
        };
        for (i, c) in chars.iter().enumerate() {
            push(&c.to_string(), &mut bag);
            if i + 1 < chars.len() {
                push(&format!("{}{}", c, chars[i + 1]), &mut bag);
            }
        }
        let norm = bag.iter().map(|x| x * x).sum::<f32>().sqrt();
        if norm > 0.0 {
            bag.iter_mut().for_each(|x| *x /= norm);
        }
        bag.to_vec()
    }
}

fn fnv1a(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in bytes {
        h ^= *b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

pub fn cosine(a: &[f32], b: &[f32]) -> f32 {
    if a.len() != b.len() || a.is_empty() {
        return 0.0;
    }
    let dot: f32 = a.iter().zip(b).map(|(x, y)| x * y).sum();
    let na = a.iter().map(|x| x * x).sum::<f32>().sqrt();
    let nb = b.iter().map(|x| x * x).sum::<f32>().sqrt();
    if na * nb == 0.0 { 0.0 } else { dot / (na * nb) }
}

/// 中文 bigram + 英文单词关键词串（FTS5 匹配用）
pub fn keywords(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut grams: Vec<String> = Vec::new();
    for i in 0..chars.len().saturating_sub(1) {
        if chars[i].is_alphanumeric() || ('\u{4e00}'..='\u{9fff}').contains(&chars[i]) {
            grams.push(format!("{}{}", chars[i], chars[i + 1]));
        }
    }
    let mut uniq: HashMap<String, ()> = HashMap::new();
    let mut out = Vec::new();
    for g in grams {
        if uniq.insert(g.clone(), ()).is_none() {
            out.push(g);
        }
        if out.len() >= 64 {
            break;
        }
    }
    out.join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn test_hash_embed_norm() {
        let v = HashEmbedder::embed_hash("你好世界");
        let n: f32 = v.iter().map(|x| x * x).sum::<f32>().sqrt();
        assert!((n - 1.0).abs() < 1e-4);
    }
    #[test]
    fn test_cosine_self() {
        let v = HashEmbedder::embed_hash("自进化 agent");
        assert!((cosine(&v, &v) - 1.0).abs() < 1e-4);
    }
}
