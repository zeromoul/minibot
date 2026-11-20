//! 检索融合（task-3 设计）：score = 0.45·cos + 0.25·BM25 + 0.15·importance + 0.10·freq + 0.05·recency；
//! 两路召回用 RRF 1/(60+rank) 融合取 top-k。实际双路召回与落库在 store.rs（MemoryStore::recall），
//! 此模块提供纯函数供复用。

/// RRF 融合：两路排名列表 → 统一分。
pub fn rrf_fuse(vec_rank: &[usize], fts_rank: &[usize], top_k: usize) -> Vec<(usize, f64)> {
    let mut score: std::collections::HashMap<usize, f64> = std::collections::HashMap::new();
    for (i, &id) in vec_rank.iter().enumerate() {
        *score.entry(id).or_default() += 1.0 / (60.0 + i as f64);
    }
    for (i, &id) in fts_rank.iter().enumerate() {
        *score.entry(id).or_default() += 1.0 / (60.0 + i as f64);
    }
    let mut pairs: Vec<(usize, f64)> = score.into_iter().collect();
    pairs.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
    pairs.truncate(top_k);
    pairs
}

/// recency 半衰期分：exp(-age_s / HALF_LIFE)。
pub fn recency_score(age_seconds: f64, half_life_seconds: f64) -> f64 {
    // 半衰语义：age == half_life 时得分恰为 0.5
    (-age_seconds / half_life_seconds * std::f64::consts::LN_2).exp()
}

/// 遗忘分（task-3）：0.4·recency + 0.3·freq + 0.3·importance − 0.1·stale；
/// <0.25 → archived。
pub fn forget_score(recency: f64, freq_norm: f64, importance: f64, stale: bool) -> f64 {
    let s = 0.4 * recency + 0.3 * freq_norm + 0.3 * importance;
    if stale { s - 0.1 } else { s }
}

pub const FORGET_THRESHOLD: f64 = 0.25;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rrf_prefers_both_lists() {
        let v = vec![1, 2, 3];
        let f = vec![1, 9, 2];
        let out = rrf_fuse(&v, &f, 3);
        assert_eq!(out[0].0, 1); // 两路都第一
    }

    #[test]
    fn recency_half_life() {
        assert!((recency_score(0.0, 3600.0) - 1.0).abs() < 1e-9);
        assert!((recency_score(3600.0, 3600.0) - 0.5).abs() < 1e-9); // 半衰语义：age==half_life → 0.5
    }

    #[test]
    fn forget_thresholds() {
        // 高频高重要性新记忆 → 不忘
        assert!(forget_score(1.0, 1.0, 1.0, false) >= FORGET_THRESHOLD);
        // 陈旧低频低重要 → 忘
        assert!(forget_score(0.1, 0.1, 0.1, true) < FORGET_THRESHOLD);
    }
}
