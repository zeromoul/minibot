//! 上下文 7 段预算（task-3）：总 10k，从后往前裁。
//! 段序：system → tools → pinned → longmem → rag → window → working。
pub const SEG_SYSTEM: usize = 2000;
pub const SEG_TOOLS: usize = 1500;
pub const SEG_PINNED: usize = 500;
pub const SEG_LONGMEM: usize = 1000;
pub const SEG_RAG: usize = 1000;
pub const SEG_WINDOW: usize = 4000;
pub const SEG_WORKING: usize = 1000;

/// 保守 token 估算：(chars + 2) / 3。中文≈1.2 tok/char，英文≈4 chars/tok，取中间偏保守。
pub fn estimate_tokens(s: &str) -> usize {
    s.chars().count().div_ceil(3)
}

/// 从后往前裁剪：保留末尾条目直到预算耗尽。
pub fn fit_from_end(items: &[String], budget: usize) -> Vec<String> {
    let mut used = 0usize;
    let mut keep = Vec::new();
    for item in items.iter().rev() {
        let t = estimate_tokens(item);
        if used + t > budget {
            break;
        }
        used += t;
        keep.push(item.clone());
    }
    keep.reverse();
    keep
}

/// 组装最终上下文；每段独立裁剪，段间用标题分隔。
pub fn build_context(segs: [(&str, &[String], usize); 7]) -> String {
    let mut out = String::new();
    for (title, items, budget) in segs {
        if items.is_empty() {
            continue;
        }
        let kept = fit_from_end(items, budget);
        if kept.is_empty() {
            continue;
        }
        out.push_str(&format!("## {title}\n"));
        for k in kept {
            out.push_str(&k);
            out.push('\n');
        }
        out.push('\n');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn test_estimate() {
        assert_eq!(estimate_tokens("abc"), 1);
        assert_eq!(estimate_tokens("中文六字测试"), 2);
    }
    #[test]
    fn test_fit_from_end() {
        let items: Vec<String> = (0..10).map(|i| format!("item{i}xx")).collect();
        let kept = fit_from_end(&items, 40); // 10 项 × 3 tok ≈ 30 ≤ 40 → 全保留
        assert_eq!(kept.len(), 10);
    }
}
