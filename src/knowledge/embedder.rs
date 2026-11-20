//! 嵌入抽象：可插拔 HTTP embedding（OpenAI 兼容 /embeddings）+ 离线兜底特征哈希向量。
//! 禁止 GPU 依赖；离线兜底为确定性 3-shingle 特征哈希 + L2 归一化。

use super::BoxError;
use std::future::Future;

pub const EMBED_BATCH: usize = 32;

pub trait Embedder: Send + Sync {
    fn dim(&self) -> usize;
    fn model_name(&self) -> &str;
    fn embed(
        &self,
        texts: &[String],
    ) -> impl Future<Output = Result<Vec<Vec<f32>>, BoxError>> + Send;
}

fn l2norm(v: &mut [f32]) {
    let n = v.iter().map(|x| x * x).sum::<f32>().sqrt();
    if n > 1e-12 {
        for x in v.iter_mut() {
            *x /= n;
        }
    }
}

/// 离线兜底：确定性特征哈希（3 字符 shingle，双哈希定桶+符号），中文可用，检索质量 estimated 弱于语义模型。
pub struct FeatureHashEmbedder {
    pub dim: usize,
    pub seed: u64,
}

impl FeatureHashEmbedder {
    pub fn new(dim: usize) -> Self {
        Self {
            dim,
            seed: 0x9E37_79B9_7F4A_7C15,
        }
    }
    fn push_shingle(&self, s: &str, v: &mut [f32]) {
        let h = super::chunk::fnv1a64_seed(s.as_bytes(), self.seed);
        let h2 = super::chunk::fnv1a64_seed(&h.to_le_bytes(), self.seed ^ 0xA5A5_A5A5_A5A5_A5A5);
        let idx = (h as usize) % self.dim;
        let sign = if h2 & 1 == 0 { 1.0 } else { -1.0 };
        v[idx] += sign;
    }
}

impl Embedder for FeatureHashEmbedder {
    fn dim(&self) -> usize {
        self.dim
    }
    fn model_name(&self) -> &str {
        "feature-hash-v1"
    }
    async fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, BoxError> {
        Ok(texts
            .iter()
            .map(|t| {
                let mut v = vec![0.0f32; self.dim];
                let chars: Vec<char> = t.chars().filter(|c| !c.is_whitespace()).collect();
                if chars.len() < 3 && !chars.is_empty() {
                    let s: String = chars.iter().collect();
                    self.push_shingle(&s, &mut v);
                }
                for w in chars.windows(3) {
                    let s: String = w.iter().collect();
                    self.push_shingle(&s, &mut v);
                }
                l2norm(&mut v);
                v
            })
            .collect())
    }
}

/// OpenAI 兼容 /embeddings 客户端。[EMBED_HTTP_BASE]=LLM_API_BASE 下挂 /embeddings；[EMBED_MODEL] 按配置。
pub struct HttpEmbedder {
    pub base: String,
    pub model: String,
    pub dim: usize,
    pub client: reqwest::Client,
}

impl HttpEmbedder {
    pub fn new(base: &str, model: &str, dim: usize) -> Self {
        Self {
            base: base.trim_end_matches('/').to_string(),
            model: model.to_string(),
            dim,
            client: reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(30))
                .build()
                .unwrap_or_default(),
        }
    }
}

impl Embedder for HttpEmbedder {
    fn dim(&self) -> usize {
        self.dim
    }
    fn model_name(&self) -> &str {
        &self.model
    }
    async fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, BoxError> {
        let url = format!("{}/embeddings", self.base);
        let resp = self
            .client
            .post(&url)
            .json(&serde_json::json!({ "model": self.model, "input": texts }))
            .send()
            .await?;
        if !resp.status().is_success() {
            return Err(format!("embedder http {}", resp.status()).into());
        }
        let j: serde_json::Value = resp.json().await?;
        let data = j
            .get("data")
            .and_then(|d| d.as_array())
            .ok_or("embedding response missing data array")?;
        let mut out = Vec::with_capacity(data.len());
        for item in data {
            let arr = item
                .get("embedding")
                .and_then(|e| e.as_array())
                .ok_or("embedding item missing vector")?;
            out.push(
                arr.iter()
                    .filter_map(|x| x.as_f64())
                    .map(|x| x as f32)
                    .collect::<Vec<f32>>(),
            );
        }
        Ok(out)
    }
}

/// 后端枚举：有 [EMBED_HTTP_BASE] 用 HTTP，否则特征哈希兜底。
pub enum EmbedBackend {
    Http(HttpEmbedder),
    Hash(FeatureHashEmbedder),
}

impl Embedder for EmbedBackend {
    fn dim(&self) -> usize {
        match self {
            Self::Http(e) => e.dim(),
            Self::Hash(e) => e.dim(),
        }
    }
    fn model_name(&self) -> &str {
        match self {
            Self::Http(e) => e.model_name(),
            Self::Hash(e) => e.model_name(),
        }
    }
    async fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, BoxError> {
        match self {
            Self::Http(e) => e.embed(texts).await,
            Self::Hash(e) => e.embed(texts).await,
        }
    }
}

pub fn new_backend(embed_http_base: Option<&str>, embed_model: &str, dim: usize) -> EmbedBackend {
    match embed_http_base {
        Some(b) if !b.trim().is_empty() => {
            EmbedBackend::Http(HttpEmbedder::new(b, embed_model, dim))
        }
        _ => EmbedBackend::Hash(FeatureHashEmbedder::new(dim)),
    }
}

/// 分批嵌入，控制单次请求大小（EMBED_BATCH=32）。
pub async fn embed_all(e: &impl Embedder, texts: &[String]) -> Result<Vec<Vec<f32>>, BoxError> {
    let mut out = Vec::with_capacity(texts.len());
    for part in texts.chunks(EMBED_BATCH) {
        out.extend(e.embed(part).await?);
    }
    Ok(out)
}
