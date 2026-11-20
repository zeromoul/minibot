//! 文本归一化、结构优先切分、FNV 哈希与 SimHash 近重复检测。

pub fn fnv1a64(data: &[u8]) -> u64 {
    fnv1a64_seed(data, 0xcbf2_9ce4_8422_2325)
}

pub fn fnv1a64_seed(data: &[u8], seed: u64) -> u64 {
    let mut h = seed;
    for &b in data {
        h ^= b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// 文档级内容指纹：fnv64 + 长度。依赖清单内不含 sha2，获批后可替换为 sha256。
pub fn content_hash(text: &str) -> String {
    format!("{:016x}:{}", fnv1a64(text.as_bytes()), text.len())
}

/// 64-bit SimHash，3 字符 shingle（对中文友好）。
pub fn simhash64(text: &str) -> u64 {
    let chars: Vec<char> = text.chars().filter(|c| !c.is_whitespace()).collect();
    let mut bits = [0i32; 64];
    for w in chars.windows(3) {
        let s: String = w.iter().collect();
        let h = fnv1a64(s.as_bytes());
        let inc: [i32; 64] = std::array::from_fn(|i| if (h >> i) & 1 == 1 { 1 } else { -1 });
        for (b, d) in bits.iter_mut().zip(inc) {
            *b += d;
        }
    }
    bits.iter().enumerate().fold(
        0u64,
        |acc, (i, &b)| if b > 0 { acc | (1u64 << i) } else { acc },
    )
}

pub fn hamming(a: u64, b: u64) -> u32 {
    (a ^ b).count_ones()
}

/// 归一化：去 \r、压缩连续空行、去行尾空白。
pub fn normalize_text(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut blank_run = 0usize;
    for line in raw.lines() {
        let line = line.trim_end();
        if line.trim().is_empty() {
            blank_run += 1;
            if blank_run > 2 {
                continue;
            }
            out.push('\n');
        } else {
            blank_run = 0;
            out.push_str(line);
            out.push('\n');
        }
    }
    out.trim().to_string()
}

#[derive(Debug, Clone)]
pub struct Chunk {
    pub seq: usize,
    pub parent_id: String,
    pub text: String,
    pub char_offset: usize,
}

#[derive(Debug, Clone)]
pub struct ChunkConfig {
    pub max_chars: usize,
    pub overlap_chars: usize,
}

/// 结构优先切分：markdown 标题/段落分节；超长节滑窗切割带重叠；小节向上合并至 max_chars。
/// parent_id = "{doc_key}#sec{n}"（父块 = 文档节，供父子召回扩展）。
pub fn chunk_document(text: &str, cfg: &ChunkConfig, doc_key: &str) -> Vec<Chunk> {
    let sections = split_sections(text);
    let mut chunks: Vec<Chunk> = Vec::new();
    let mut seq = 0usize;
    let mut cur: Vec<String> = Vec::new();
    let mut cur_parent = String::new();

    for (idx, (sec, _heading)) in sections.into_iter().enumerate() {
        let parent = format!("{doc_key}#sec{idx}");
        let sec_len = sec.chars().count();
        if sec_len > cfg.max_chars {
            if !cur.is_empty() {
                let t = cur.join("\n");
                push_chunk(&mut chunks, &mut seq, &cur_parent, &t, 0);
                cur = Vec::new();
            }
            window_cut(
                &sec,
                cfg.max_chars,
                cfg.overlap_chars,
                &parent,
                &mut chunks,
                &mut seq,
            );
            cur_parent = parent;
        } else if cur.is_empty() {
            cur_parent = parent;
            cur.push(sec);
        } else {
            let cur_len: usize = cur.iter().map(|s| s.chars().count()).sum();
            if cur_len + sec_len <= cfg.max_chars {
                cur.push(sec);
            } else {
                let t = cur.join("\n");
                push_chunk(&mut chunks, &mut seq, &cur_parent, &t, 0);
                cur_parent = parent;
                cur = vec![sec];
            }
        }
    }
    if !cur.is_empty() {
        let t = cur.join("\n");
        push_chunk(&mut chunks, &mut seq, &cur_parent, &t, 0);
    }
    chunks
}

fn push_chunk(chunks: &mut Vec<Chunk>, seq: &mut usize, parent: &str, text: &str, offset: usize) {
    chunks.push(Chunk {
        seq: *seq,
        parent_id: parent.to_string(),
        text: text.to_string(),
        char_offset: offset,
    });
    *seq += 1;
}

fn window_cut(
    sec: &str,
    max: usize,
    overlap: usize,
    parent: &str,
    chunks: &mut Vec<Chunk>,
    seq: &mut usize,
) {
    let v: Vec<char> = sec.chars().collect();
    let mut i = 0usize;
    while i < v.len() {
        let j = (i + max).min(v.len());
        let piece: String = v[i..j].iter().collect();
        push_chunk(chunks, seq, parent, &piece, i);
        if j == v.len() {
            break;
        }
        let next = j.saturating_sub(overlap.max(1));
        i = if next <= i { j } else { next }; // 保证前进
    }
}

fn split_sections(text: &str) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    let mut cur: Vec<&str> = Vec::new();
    let mut parent = "body".to_string();
    for line in text.lines() {
        let is_h = line.starts_with('#') && !line.starts_with("#!");
        if is_h && !cur.is_empty() {
            out.push((cur.join("\n"), parent.clone()));
            cur.clear();
        }
        if is_h {
            parent = line.trim_matches('#').trim().chars().take(48).collect();
        }
        cur.push(line);
    }
    if !cur.is_empty() {
        out.push((cur.join("\n"), parent));
    }
    out.retain(|(s, _)| !s.trim().is_empty());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunking_respects_max_chars() {
        let cfg = ChunkConfig {
            max_chars: 100,
            overlap_chars: 10,
        };
        let text = "## 节一\n".to_string()
            + &"机器人记忆系统支持向量检索与关键词检索混合排序。".repeat(30);
        let chunks = chunk_document(&text, &cfg, "d1");
        assert!(chunks.len() > 1);
        for c in &chunks {
            assert!(
                c.text.chars().count() <= 100,
                "chunk too long: {}",
                c.text.chars().count()
            );
        }
        // 相邻滑窗块有重叠：第二块起点必须前进且带重叠
        assert!(chunks[1].char_offset > 0);
    }

    #[test]
    fn simhash_near_duplicate() {
        let base = "机器人记忆系统支持向量检索与关键词检索混合排序并按衰减频率加权。".repeat(6);
        let a = simhash64(&base);
        let b = simhash64(&base.replace("混合排序", "混合排序、"));
        let c = simhash64("Totally unrelated corpus about database indexes and query planners.");
        assert!(
            hamming(a, b) < hamming(a, c),
            "near-dup {} far {}",
            hamming(a, b),
            hamming(a, c)
        );
    }

    #[test]
    fn content_hash_stable_and_length_sensitive() {
        assert_eq!(content_hash("abc"), content_hash("abc"));
        assert_ne!(content_hash("abc"), content_hash("abcd"));
    }
}
