# minibot 知识库与数据工程设计（task-5 / 知识库与数据工程专家）

> 结论先行：知识库落在 SQLite 单库内（rusqlite + FTS5 trigram + BLOB 向量暴力扫描），不引入 FAISS/Milvus/pgvector；
> 摄入→切分→嵌入→索引→RRF 双路检索→增量扫描→软删/回滚/保留策略全链路已实现并可 `cargo test` 复现（见 `.kb-verify/`）。
> IM 会话知识带 `conversation_id` + `expires_at`，权限在 SQL 层过滤（数据层过滤，非检索后过滤）。

## 1. 数据管线（摄入）

```
Source(LocalFile | URL | IM Attachment)
  → RawDoc { uri, kind, bytes }
  → Parser（v1: UTF-8 直读 + markdown/html 剥离；PDF/OCR 留 Parser trait 插槽）
  → normalize_text（去 \r、压缩连续空行）
  → 质量闸门：min_text_chars=20，低于跳过记 SkippedDirty；UTF-8 lossy 解码占比>5% 建议丢弃（采集端判断）
  → 去重两道：
      文档级 content_hash（fnv64+length，全库去重 SkippedDuplicate）
      块级 simhash64（3-char shingle，同文档内 hamming<=3 跳过）
  → chunk_document → embed_all → 事务写库（kb_documents / kb_chunks / kb_fts / kb_ops）
```

- URL 抓取复用 reqwest（依赖清单内已有），HTML 剥标签为 v2 增强，v1 先支持 text/markdown/csv。
- IM 附件 `[ATTACHMENT]`：入库时 `acl_scope="group:<gid>"|"user:<uid>"`、`conversation_id=[CONVERSATION_ID]`、
  `expires_at=now+保留天数`（默认建议 7 天，可配置）；到期由 `sweep_expired` 软删。
- 会话历史消息按 `[CONVERSATION_ID]` 入库同样带时效；**跨会话知识复用需显式授权**：提升 `acl_scope` 到
  `public/internal` 必须写一条 `kb_ops` 审计（op=`acl_promote`），由主 Agent 的授权门执行。

## 2. 切分策略（已实现 chunk.rs）

- 结构优先：markdown `#` 标题分节（parent_id = `{source_id}#sec{n}`，父块=文档节）；超长节（>max_chars）
  滑窗切割，overlap 保证边界语义连续；小节向上合并到 max_chars。
- 参数（estimated，召回评测后调）：`max_chunk_chars=1200`（约中文 600 token）、`overlap_chars=150`、
  `min_text_chars=20`。长文档天然受控；表格按 CSV 行保留，整表进一个 chunk（≤max_chars）。
- token_est：中文字符数/2（粗估），供上下文预算与检索截断。

## 3. 索引构建

- **关键词路**：FTS5 `tokenize='trigram'`（bundled SQLite ≥3.46，中文可子串匹配；<3 字符查询返回空，走向量腿兜底）。
  外部内容表（`content='kb_chunks'`）手动同步：插入 `INSERT INTO kb_fts(rowid,text)`，删除
  `INSERT INTO kb_fts(kb_fts,rowid,text) VALUES('delete',...)`——手动同步比 trigger 可控、可审计。
- **向量路**：`embedding BLOB`（f32 LE）+ 暴力余弦扫描，`vec_scan_limit=200000` 行护栏。
  容量规划（estimated）：100k 块 × 512 维 × 4B = 200MB，全表扫描一次 ~100-300ms（Windows SSD，measured 需复测）；
  超 50 万块再迁 sqlite-vec 或外置库，接口不变（Embedder trait + KbStore::search）。
- **嵌入**：`Embedder` trait 双实现——`HttpEmbedder`（[EMBED_HTTP_BASE]=LLM_API_BASE 的 OpenAI 兼容
  /embeddings，[EMBED_MODEL] 指定，批次 32，超时 30s）与 `FeatureHashEmbedder`（确定性 3-shingle 特征哈希，
  dim=512，离线兜底）。`new_backend()` 按 [EMBED_HTTP_BASE] 是否配置自动选择。HTTP 失败时上层可 catch
  后换 Hash 后端重试（降级链）。
- **融合**：RRF，`score = 0.6/(60+vec_rank) + 0.4/(60+fts_rank)`；每腿各自 SQL WHERE 过滤
  `acl_scope=? AND deleted_at IS NULL`（数据层权限过滤），再取 top-k。

## 4. 增量更新与回滚

- `kb_documents.fingerprint = "mtime:{nanos}"`（URL 用 etag，附件用 msg_id+ts）。扫描比对 fingerprint+content_hash，
  不变→Unchanged 零成本；变更→旧版本块软删（FTS 同步移除）→ 重切重嵌 → `index_version=old+1` 写入，旧版本块
  保留在库（deleted_at 非空）供回滚。
- `rollback_document(source_id, to_version)`：软删当前版 → 复活历史版 → FTS 重建 → 审计。
- `purge_old_versions(source_id, keep=1)`：硬删旧版本控制体积。建议每次成功 update 后调用。
- 全库重建：新库文件 `kb_v{n}.sqlite3` 建好 → 原子改名替换 → 回滚 = 改回旧文件名（[INDEX_VERSION] 单调递增）。
- 所有写操作进 `kb_ops`（ts/op/source_id/detail），满足"自进化写库前有审计记录，可回滚"。

## 5. 数据质量

- 脏数据识别：文本 <20 字符、UTF-8 lossy 比例 >5%、解析失败计入 ScanReport.errors（落盘 RESULT 日志）。
- 去重：文档级精确哈希（跨 source_id 去重）+ 块级 SimHash（同文档近重复）。跨文档近重复留给召回阶段合并。
- 召回评测：留 20 组 (query, 期望 source_id) 标注，跑 `search()` 计 recall@5；FeatureHash 兜底目标 ≥0.6（estimated），
  HTTP 语义模型目标 ≥0.85（estimated）。复测命令见 §7。
- 软删一致性：FTS 与 kb_chunks 必须同事务同步（已实现），否则出现"删了还搜得到"幽灵块。

## 6. 占位符表

| 占位符 | 取值 |
| --- | --- |
| [SOURCE_DIR] | 文档根目录，默认 `./docs`；`incremental_scan_dir(SOURCE_DIR, &["md","txt","csv","html"])` |
| [CHUNK_SIZE] | `max_chunk_chars=1200`（≈中文600 token），overlap 150；召回评测后调整 |
| [EMBED_MODEL] | HTTP 嵌入模型名，如 `text-embedding-3-small`；离线兜底固定 `feature-hash-v1` |
| [EMBED_HTTP_BASE] | LLM_API_BASE 下挂 /embeddings 的 base；空/未配置→特征哈希兜底 |
| [VECTOR_DB] | 决策：SQLite 内嵌（无外置库）；>50 万块迁移 sqlite-vec |
| [INDEX_VERSION] | `kb_documents.index_version` 单调递增；全库重建用库文件名 `kb_v{n}.sqlite3` |
| [CONVERSATION_ID] | QQ 群/单聊会话 id（group_openid/user_openid），写入 kb_chunks.conversation_id |
| [ATTACHMENT] | 群聊附件：下载后作为 RawDoc{kind:"attachment"} 入库，expires_at 必填 |

## 7. 执行与验证（全部 measured，除非标注 estimated）

```bash
cd C:\Users\25375\Desktop\minibot\.kb-verify
cargo test          # 实测：5 passed, 0 failed（chunk 3 项 + index 2 项）
```

实测过程中修复的关键缺陷（measured，回归用例已固化在 roundtrip 测试中）：
`chunk_id` 原为 `{source_id}:{seq}`，配合 `ON CONFLICT(chunk_id) DO UPDATE` 在文档更新时会把旧版本块原地覆写
（deleted_at 重置、index_version 改写），导致历史版本丢失、rollback 返回 0。已改为
`chunk_id = "{source_id}:v{index_version}:{seq}"`，每版本独立行，回滚/审计语义正确。

最小验证命令（入库+检索 roundtrip，已由测试覆盖）：
`cargo test knowledge::index::tests::ingest_increment_search_rollback_roundtrip`

数字标注：编译/测试通过 = measured；向量扫描耗时、召回率 = estimated（复测命令：构造 20 组标注对后运行
`KbStore::search` 统计 recall@5；容量测试：灌 10 万块后测 `search` 耗时）。

## 8. 失败分支

1. **FTS 查询语法错**（query 含 `"` 等保留符）：已做 `replace('"'," ")`；极端字符仍可能报错 → catch 后只走向量腿。
2. **HTTP 嵌入端不可用/限频**：`embed_all` 返回 Err → 上层 catch 换 `FeatureHashEmbedder` 重试（降级），但需记录
   embed_model 字段不一致——检索时不同 model 的向量混算会失真，故换后端要整库重嵌或按 `embed_model` 过滤（当前实现按 model 字段过滤留给 v2，风险已知）。
3. **FTS 与正文不同步**（崩溃中断事务）：全部同步操作在单个事务内（unchecked_transaction），崩溃回滚；WAL 模式兜底。
4. **向量暴力扫描超时**：vec_scan_limit 护栏 + 失败分支 2 的容量迁移路径。

## 9. 回滚清理

- 单文档：`rollback_document(source_id, to_version)` / `soft_delete_document(source_id, reason)`。
- 历史体积：`purge_old_versions(source_id, keep=1)`。
- 全库：删 `kb_v{n}.sqlite3` 改回旧文件名；测试残留目录 `kb_scan_*` 由测试自清理。
- 验证夹具：删除 `.kb-verify/` 即可（不影响主工程），或保留作为回归夹具。

## 10. 与其他成员的接口（handoff 项）

- 依赖增量（主 Cargo.toml）：tokio、reqwest(json)、rusqlite(bundled)、serde/serde_json —— `.kb-verify/Cargo.toml`
  即精确版本清单，供架构成员合并。
- `src/knowledge/` 已在主工程落位；`src/lib.rs` 目前仅 `pub mod knowledge;`，架构成员合并 main.rs 时保留该声明即可。
- 与记忆检索专家（task-3）：长期记忆表归 task-3；本模块只建 `kb_*` 表，避免表名冲突；嵌入 trait `Embedder`
  可直接复用。检索相关性里"衰减+频率"加权由 task-3 的记忆检索实现，本模块输出 RRF 分数。
- 与防护专家（task-8）：`kb_ops` 审计表可直接作为防护审计数据源；acl_promote 需接入授权门。
