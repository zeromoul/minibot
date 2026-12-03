//! 周期维护：Supervisor 孤儿回收、短期记忆压缩、长期记忆 Dream 沉淀、人格/技能演化、遗忘扫描。
//!
//! 全部为自由函数（只依赖 db/hot/supervisor/config），与 `Runtime` 私有字段无关，
//! 从 `runtime.rs` 迁出（原 :2179-2479）。

use std::sync::Arc;

use serde_json::json;
use tracing::{info, warn};

use crate::agent::Supervisor;
use crate::config::Config;
use crate::context::compress::Compression;
use crate::context::store::MemoryStore;
use crate::error::{AppError, AppResult};
use crate::hotcfg::HotCfg;
use crate::llm::client::{LlmClient, RouteKind};
use crate::store::db::Db;
use rusqlite::params;
use std::time::Duration;

/// 周期维护：Supervisor 孤儿回收 30s 一次；长期记忆遗忘扫描 10min 一次。
pub async fn maintenance_loop(db: Arc<Db>, hot: Arc<HotCfg>, supervisor: Supervisor) {
    let mut reap = tokio::time::interval(crate::agent::REAP_INTERVAL);
    let mut forget = tokio::time::interval(Duration::from_secs(600));
    let mut purge = tokio::time::interval(Duration::from_secs(3600));
    // 空闲压缩 / Dream 沉淀节拍器（0 = 禁用对应分支）；节拍按启动时配置定，
    // 具体阈值在每次 tick 内现取 hot（改配置无需重启）
    let boot = hot.get();
    let idle_secs = if boot.memory.idle_compress_minutes == 0 {
        0
    } else {
        60
    };
    let dream_secs = if boot.memory.dream_minutes == 0 {
        0
    } else {
        boot.memory.dream_minutes * 60
    };
    let mut idle_tick = tokio::time::interval(Duration::from_secs(idle_secs.max(1)));
    let mut dream_tick = tokio::time::interval(Duration::from_secs(dream_secs.max(1)));
    idle_tick.reset();
    dream_tick.reset();
    loop {
        let cfg = hot.get();
        tokio::select! {
            _ = reap.tick() => {
                match supervisor.reap() {
                    Ok(v) if !v.is_empty() => info!("reap_orphans: {v:?}"),
                    Ok(_) => {}
                    Err(e) => warn!("reap_orphans 失败: {e}"),
                }
            }
            _ = forget.tick() => {
                match MemoryStore::new(&db).sweep_forget(cfg.memory.forget_half_life_hours, cfg.memory.long_max_items) {
                    Ok((archived, forgotten)) if archived > 0 || forgotten > 0 => {
                        info!("遗忘扫描: archived={archived} forgotten={forgotten}");
                    }
                    Ok(_) => {}
                    Err(e) => warn!("sweep_forget 失败: {e}"),
                }
            }
            _ = purge.tick() => {
                // 消息/任务保留期清除：防 agent_messages 与 tasks 表无限膨胀。
                match supervisor.store.purge_messages(
                    cfg.memory.msg_retention_days as i64,
                    (cfg.memory.msg_retention_days as i64).min(3),
                ) {
                    Ok(n) if n > 0 => info!("信封清除: {n} 条"),
                    Ok(_) => {}
                    Err(e) => warn!("purge_messages 失败: {e}"),
                }
                match supervisor.store.purge_tasks(cfg.memory.task_retention_days as i64) {
                    Ok(n) if n > 0 => info!("终结任务清除: {n} 个"),
                    Ok(_) => {}
                    Err(e) => warn!("purge_tasks 失败: {e}"),
                }
                // 轮次权限快照与消息同寿命（多留 1 天余量）
                let snap_cutoff =
                    Db::now_ms() - (cfg.memory.msg_retention_days as i64 + 1) * 86_400_000;
                let pruned = crate::confirm::ConfirmGrants::new(db.clone())
                    .prune_turns(snap_cutoff);
                if pruned > 0 {
                    info!("轮次快照清除: {pruned} 条");
                }
            }
            _ = idle_tick.tick() => {
                // AutoCompact 空闲自动压缩：空闲会话后台压，不等下一条消息。
                // LLM 客户端按 tick 惰性建一个复用（原来每会话每 tick 新建一个，
                // 「空闲但压不动」的会话会把就绪日志刷成每分钟一条）。
                if idle_secs > 0 {
                    match Compression::new(&db).idle_conv_ids(
                        cfg.memory.idle_compress_minutes,
                        cfg.memory.idle_compress_min_msgs,
                    ) {
                        Ok(convs) => {
                            let short_max = cfg.memory.short_max_msgs;
                            let mut llm: Option<LlmClient> = None;
                            for conv in convs {
                                if !Compression::new(&db)
                                    .has_compressible(&conv, short_max)
                                    .unwrap_or(false)
                                {
                                    continue;
                                }
                                if llm.is_none() {
                                    llm = llm_for_maintenance(&cfg, &db);
                                }
                                if Compression::new(&db)
                                    .maybe_compress(&conv, short_max, llm.as_ref())
                                    .await
                                    .unwrap_or(false)
                                {
                                    info!("空闲压缩: {conv}");
                                }
                            }
                        }
                        Err(e) => warn!("idle_conv_ids 失败: {e}"),
                    }
                }
            }
            _ = dream_tick.tick() => {
                // Dream 式沉淀：把近期会话摘要蒸馏成长期记忆（facts/rules）。
                if dream_secs > 0 {
                    match dream_digest(&db, &cfg, &llm_for_maintenance(&cfg, &db)).await {
                        Ok((added, promoted)) if added > 0 || promoted > 0 => {
                            info!("Dream 沉淀: 新增 {added} 条, 提升 {promoted} 条");
                        }
                        Ok(_) => {}
                        Err(e) => warn!("Dream 沉淀失败: {e}"),
                    }
                }
            }
        }
    }
}

/// 维护任务的 LLM 句柄（复用全局配置构建；构建失败返回 None → 走离线兜底）。
fn llm_for_maintenance(cfg: &Config, _db: &Arc<Db>) -> Option<LlmClient> {
    LlmClient::new(&cfg.llm).into()
}

/// Dream 沉淀：读最近 6 条会话摘要 + 近期低重要度记忆，让 LLM 蒸馏出值得
/// 长期保留的事实/规则，写回 memories 表；已存在的高重要度条目跳过。
/// nanobot Dream 的 SQLite 等效实现（无文件态 SOUL/MEMORY.md，落 memories）。
async fn dream_digest(
    db: &Arc<Db>,
    cfg: &Config,
    llm: &Option<LlmClient>,
) -> AppResult<(usize, usize)> {
    use crate::context::embedder::Embedder;

    // 1) 收集材料：全部会话的最新摘要（栈头=最新）——锁作用域块包裹，不含 await
    let stacks: Vec<(String, String)> = {
        let conn = db.lock();
        let mut stmt = conn
            .prepare("SELECT conv_id, summary_stack FROM context_state ORDER BY updated_ts DESC LIMIT 20")
            .map_err(AppError::Db)?;
        let rows: Vec<(String, String)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .map_err(AppError::Db)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(AppError::Db)?;
        rows
    };

    let mut material = String::new();
    for (conv, stack) in &stacks {
        if let Ok(arr) = serde_json::from_str::<Vec<String>>(stack)
            && let Some(latest) = arr.first()
        {
            material.push_str(&format!("[会话 {conv}] {latest}\n"));
        }
    }
    if material.trim().is_empty() {
        return Ok((0, 0));
    }

    // 2) LLM 蒸馏：输出 JSON 行数组 [{kind, content, importance}]
    let distilled: Vec<(String, String, f32)> = match llm {
        Some(llm) => {
            let prompt = format!(
                "以下是若干会话的近期摘要。请提炼出值得长期保留的\"事实/偏好/经验规则\"，\
                 每条独立、自包含（不含指代）。只输出 JSON 数组，元素形如 \
                 {{\"kind\":\"fact|pref|skill|soul\",\"content\":\"...\",\"importance\":0.0-1.0}}。\
                 kind 语义：fact=客观事实，pref=用户稳定偏好，skill=可复用经验，\
                 soul=跨任务的通用行为准则（语气、原则、做事方式）。\
                 最多 8 条，没有值得保留的就输出 []。\n\n{material}"
            );
            let messages = [json!({"role": "user", "content": prompt})];
            match llm
                .complete(RouteKind::Summarize, &messages, false, "dream", "dream", db)
                .await
            {
                Ok(out) => parse_dream_json(&out),
                Err(_) => Vec::new(),
            }
        }
        None => Vec::new(),
    };

    // 2.4) 技能演化材料：skill 条目追加进 <skills>/learned/SKILL.md
    let skill_items: Vec<String> = distilled
        .iter()
        .filter(|(k, _, _)| k == "skill")
        .map(|(_, c, _)| c.clone())
        .collect();

    // 2.5) 人格演化材料：soul/pref 条目同时写进 SOUL.md / USER.md（P2）
    let persona_items: Vec<(String, String)> = distilled
        .iter()
        .filter(|(k, _, _)| k == "soul" || k == "pref")
        .map(|(k, c, _)| (k.clone(), c.clone()))
        .collect();

    // 3) 写回 memories（查重：同 content 已存在则提升 importance 而非重复插入）
    let store = MemoryStore::new(db);
    let embedder = Embedder::from_cfg(&cfg.llm);
    let mut added = 0usize;
    let mut promoted = 0usize;
    for (kind, content, importance) in distilled {
        let exists: Option<i64> = {
            let conn = db.lock();
            conn.query_row(
                "SELECT id FROM memories WHERE content=?1 AND status='active' LIMIT 1",
                params![content],
                |r| r.get(0),
            )
            .ok()
        };
        if let Some(id) = exists {
            let conn = db.lock();
            let _ = conn.execute(
                "UPDATE memories SET importance=MIN(1.0, importance+0.1), access_count=access_count+1 WHERE id=?1",
                params![id],
            );
            promoted += 1;
        } else {
            let emb = embedder.embed(&content).await.ok();
            let _ = store.add(
                "global",
                "",
                "",
                &kind,
                &content,
                "",
                emb.as_ref(),
                importance.clamp(0.0, 1.0),
                "dream",
            );
            added += 1;
        }
    }
    // 4) 人格演化（护栏在 persona::evolve 内部：≤5 条/轮、≤8000 字、拒写凭据、git 提交）
    if !persona_items.is_empty() {
        let report = crate::persona::evolve(&crate::service::home(), &persona_items);
        if !report.soul_added.is_empty() || !report.user_added.is_empty() {
            tracing::info!(
                soul = report.soul_added.len(),
                user = report.user_added.len(),
                dupe = report.skipped_dupe,
                guard = report.skipped_guard,
                committed = report.committed,
                "人格已演化"
            );
        }
    }

    // 4.5) 技能演化：Dream 的 skill 条目写进 learned 技能（下一轮扫描即生效）
    if !skill_items.is_empty() {
        match crate::skills::append_learned(&cfg.skills.dir, &skill_items, 5) {
            Ok(0) => {}
            Ok(n) => tracing::info!(added = n, "技能已演化（learned）"),
            Err(e) => tracing::warn!(err = %e, "技能演化写入失败"),
        }
    }

    // 5) 遗忘：reviewed_at 老化（未引用满 N 天降权、降权满 M 天删除）
    {
        let forget_days = cfg.memory.persona_forget_days;
        let drop_days = cfg.memory.persona_drop_days;
        let cutoff = Db::now_ms() - i64::from(forget_days) * 86_400_000;
        let db_f = db.clone();
        let referenced = move |content: &str| -> bool {
            let conn = db_f.lock();
            conn.query_row(
                "SELECT access_count, last_access_ts FROM memories \
                 WHERE content=?1 AND status='active' LIMIT 1",
                params![content],
                |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)),
            )
            .map(|(n, ts)| n > 0 || ts > cutoff)
            .unwrap_or(false)
        };
        let rep =
            crate::persona::forget(&crate::service::home(), forget_days, drop_days, &referenced);
        if rep.refreshed + rep.demoted + rep.dropped > 0 {
            tracing::info!(
                refreshed = rep.refreshed,
                demoted = rep.demoted,
                dropped = rep.dropped,
                committed = rep.committed,
                "人格遗忘完成"
            );
        }
    }

    Ok((added, promoted))
}

/// 解析 Dream LLM 输出（容忍 ```json 围栏；坏行丢弃）。
fn parse_dream_json(out: &str) -> Vec<(String, String, f32)> {
    let text = out.trim();
    let text = text
        .strip_prefix("```json")
        .or_else(|| text.strip_prefix("```"))
        .unwrap_or(text)
        .strip_suffix("```")
        .unwrap_or(text)
        .trim();
    serde_json::from_str::<Vec<serde_json::Value>>(text)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|v| {
            let kind = v.get("kind")?.as_str()?.to_string();
            let content = v.get("content")?.as_str()?.trim().to_string();
            if content.is_empty() {
                return None;
            }
            let importance = v.get("importance").and_then(|x| x.as_f64()).unwrap_or(0.5) as f32;
            Some((kind, content, importance))
        })
        .collect()
}
