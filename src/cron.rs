//! 用户级定时任务（nanobot cron 同款）：at 一次性 / every 间隔 / cron 表达式，
//! 到点把 message 作为一轮 agent 任务在创建它的会话里执行并回投结果。
//! heartbeat 是受保护的系统任务（不可暂停/删除），投递目标动态选最近活跃会话。
//!
//! 停机不补跑（nanobot 同款）：recurring 错过等下次；过去的一次性不跑。
//! cron 表达式按主机本地时区解析（chrono Local）。

use crate::error::{AppError, AppResult};
use crate::store::db::Db;
use rusqlite::params;
use serde_json::json;
use std::sync::Arc;

/// 受保护的系统任务名（不可暂停/删除，nanobot heartbeat 同款）。
pub const PROTECTED_NAMES: &[&str] = &["heartbeat"];

#[derive(Debug, Clone)]
pub struct CronJob {
    pub id: String,
    pub name: String,
    /// 投递会话（group:/c2c:）；空 = heartbeat 动态目标
    pub conv_id: String,
    pub user_id: String,
    /// at | every | cron
    pub kind: String,
    pub at_ms: Option<i64>,
    pub every_ms: Option<i64>,
    pub cron_expr: Option<String>,
    pub message: String,
    pub enabled: bool,
    pub next_run_ms: i64,
    pub last_run_ms: Option<i64>,
    pub run_count: i64,
}

impl CronJob {
    fn from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: r.get(0)?,
            name: r.get(1)?,
            conv_id: r.get(2)?,
            user_id: r.get(3)?,
            kind: r.get(4)?,
            at_ms: r.get(5)?,
            every_ms: r.get(6)?,
            cron_expr: r.get(7)?,
            message: r.get(8)?,
            enabled: r.get::<_, i64>(9)? != 0,
            next_run_ms: r.get(10)?,
            last_run_ms: r.get(11)?,
            run_count: r.get(12)?,
        })
    }

    pub fn summary_json(&self) -> serde_json::Value {
        json!({
            "id": self.id,
            "name": self.name,
            "kind": self.kind,
            "conv_id": self.conv_id,
            "message": self.message,
            "enabled": self.enabled,
            "next_run_ms": self.next_run_ms,
            "run_count": self.run_count,
        })
    }
}

#[derive(Clone)]
pub struct CronStore {
    db: Arc<Db>,
}

impl CronStore {
    pub fn new(db: Arc<Db>) -> Self {
        Self { db }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn create(
        &self,
        name: &str,
        conv_id: &str,
        user_id: &str,
        kind: &str,
        at_ms: Option<i64>,
        every_ms: Option<i64>,
        cron_expr: Option<&str>,
        message: &str,
    ) -> AppResult<CronJob> {
        let now = Db::now_ms();
        let next = compute_next_run(kind, at_ms, every_ms, cron_expr, now)?
            .ok_or_else(|| AppError::ParamError("schedule 已过期（一次性时间在过去）".into()))?;
        let id = format!("cron-{}-{:06x}", now, rand_suffix());
        self.db.lock().execute(
            "INSERT INTO cron_jobs(id,name,conv_id,user_id,schedule_kind,at_ms,every_ms,cron_expr,message,enabled,next_run_ms,run_count,created_ms)
             VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,1,?10,0,?11)",
            params![id, name, conv_id, user_id, kind, at_ms, every_ms, cron_expr, message, next, now],
        )
        .map_err(AppError::Db)?;
        Ok(self.get(&id).expect("刚插入的行必存在"))
    }

    pub fn get(&self, id: &str) -> Option<CronJob> {
        self.db
            .lock()
            .query_row("SELECT id,name,conv_id,user_id,schedule_kind,at_ms,every_ms,cron_expr,message,enabled,next_run_ms,last_run_ms,run_count FROM cron_jobs WHERE id=?1", params![id], CronJob::from_row)
            .ok()
    }

    /// conv_id=None = 全部（admin 用）；Some = 只看本会话。
    pub fn list(&self, conv_id: Option<&str>) -> Vec<CronJob> {
        const COLS: &str = "id,name,conv_id,user_id,schedule_kind,at_ms,every_ms,cron_expr,message,enabled,next_run_ms,last_run_ms,run_count";
        let conn = self.db.lock();
        let map_rows = |rows: rusqlite::MappedRows<'_, _>| -> Vec<CronJob> {
            rows.filter_map(Result::ok).collect()
        };
        match conv_id {
            Some(c) => {
                let sql =
                    format!("SELECT {COLS} FROM cron_jobs WHERE conv_id=?1 ORDER BY next_run_ms");
                let mut stmt = match conn.prepare(&sql) {
                    Ok(s) => s,
                    Err(_) => return Vec::new(),
                };
                stmt.query_map(rusqlite::params![c], CronJob::from_row)
                    .map(map_rows)
                    .unwrap_or_default()
            }
            None => {
                let sql = format!("SELECT {COLS} FROM cron_jobs ORDER BY next_run_ms");
                let mut stmt = match conn.prepare(&sql) {
                    Ok(s) => s,
                    Err(_) => return Vec::new(),
                };
                stmt.query_map([], CronJob::from_row)
                    .map(map_rows)
                    .unwrap_or_default()
            }
        }
    }

    pub fn set_enabled(&self, id: &str, enabled: bool) -> AppResult<()> {
        let n = self
            .db
            .lock()
            .execute(
                "UPDATE cron_jobs SET enabled=?2 WHERE id=?1",
                params![id, enabled as i64],
            )
            .map_err(AppError::Db)?;
        if n == 0 {
            return Err(AppError::ParamError(format!("任务不存在: {id}")));
        }
        Ok(())
    }

    pub fn delete(&self, id: &str) -> AppResult<()> {
        let n = self
            .db
            .lock()
            .execute("DELETE FROM cron_jobs WHERE id=?1", params![id])
            .map_err(AppError::Db)?;
        if n == 0 {
            return Err(AppError::ParamError(format!("任务不存在: {id}")));
        }
        Ok(())
    }

    pub fn is_protected(name: &str) -> bool {
        PROTECTED_NAMES.contains(&name)
    }

    /// 到点任务（enabled=1 且 next_run_ms<=now）。
    pub fn due(&self, now_ms: i64) -> Vec<CronJob> {
        self.db
            .lock()
            .prepare("SELECT id,name,conv_id,user_id,schedule_kind,at_ms,every_ms,cron_expr,message,enabled,next_run_ms,last_run_ms,run_count FROM cron_jobs WHERE enabled=1 AND next_run_ms<=?1 ORDER BY next_run_ms")
            .and_then(|mut s| {
                s.query_map(params![now_ms], CronJob::from_row)
                    .map(|rows| rows.filter_map(Result::ok).collect())
            })
            .unwrap_or_default()
    }

    /// 记一次运行并推进调度；at 一次性跑完自动停用（nanobot：过去的一次性不跑）。
    pub fn mark_run(&self, id: &str, now_ms: i64, next_run_ms: Option<i64>) {
        let conn = self.db.lock();
        let _ = conn.execute(
            "UPDATE cron_jobs SET last_run_ms=?2, run_count=run_count+1,
             next_run_ms=COALESCE(?3,next_run_ms),
             enabled=CASE WHEN ?3 IS NULL THEN 0 ELSE enabled END
             WHERE id=?1",
            params![id, now_ms, next_run_ms],
        );
    }

    /// 派发前原子占位：把该任务从「到点」摘走（推进 next_run / 一次性停用 / run_count+1）。
    /// 与 `due()` 组成 CAS——执行一轮要几分钟，若等跑完才推进水位，30s 调度 tick 会
    /// 把同一到点反复派发（实测一次巡检计划跑出 8 个 trace、7 份重复报告）。
    /// 返回 false = 已被并发 tick 占走，本次跳过。
    pub fn claim_due(&self, id: &str, now_ms: i64, next_run_ms: Option<i64>) -> bool {
        let conn = self.db.lock();
        conn.execute(
            "UPDATE cron_jobs SET last_run_ms=?2, run_count=run_count+1,
             next_run_ms=COALESCE(?3,next_run_ms),
             enabled=CASE WHEN ?3 IS NULL THEN 0 ELSE enabled END
             WHERE id=?1 AND enabled=1 AND next_run_ms<=?2",
            params![id, now_ms, next_run_ms],
        )
        .map(|n| n > 0)
        .unwrap_or(false)
    }

    /// 清除遗留的重复 heartbeat 任务（name=heartbeat 但 id≠'heartbeat'）。
    /// 早期版本按生成 id 建 heartbeat，重启会堆积（实测 10 条并存、run_count 90/46）；
    /// 现行装配按 id='heartbeat' upsert，这里只做旧数据一次性回收。
    pub fn purge_duplicate_heartbeat(&self) -> usize {
        self.db
            .lock()
            .execute(
                "DELETE FROM cron_jobs WHERE name='heartbeat' AND id<>'heartbeat'",
                [],
            )
            .unwrap_or(0)
    }
}

/// 请求级随机后缀（无 rand 依赖：进程内 AtomicU64 + 时间戳已足够唯一）。
fn rand_suffix() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    SEQ.fetch_add(1, Ordering::Relaxed)
}

/// 计算下次运行时间；None = 无下次（一次性已过期/跑完）。
pub fn compute_next_run(
    kind: &str,
    at_ms: Option<i64>,
    every_ms: Option<i64>,
    cron_expr: Option<&str>,
    now_ms: i64,
) -> AppResult<Option<i64>> {
    match kind {
        "at" => match at_ms {
            Some(t) if t > now_ms => Ok(Some(t)),
            _ => Ok(None),
        },
        "every" => {
            let e = every_ms.ok_or_else(|| AppError::ParamError("every 缺 every_ms".into()))?;
            Ok(Some(now_ms + e.max(1000)))
        }
        "cron" => {
            let expr = cron_expr.ok_or_else(|| AppError::ParamError("cron 缺 cron_expr".into()))?;
            Ok(cron_next(expr, now_ms))
        }
        _ => Err(AppError::ParamError(format!("未知调度类型: {kind}"))),
    }
}

// ── 最小 5 字段 cron 解析器（分 时 日 月 周）：支持 * , - / 与数字；周 0/7=周日 ──

fn parse_field(field: &str, min: u32, max: u32) -> AppResult<Vec<u32>> {
    let mut out = std::collections::BTreeSet::new();
    for part in field.split(',') {
        let (range, step) = match part.split_once('/') {
            Some((r, s)) => (
                r,
                s.parse::<u32>()
                    .map_err(|_| AppError::ParamError(format!("cron 步长非法: {part}")))?,
            ),
            None => (part, 1),
        };
        if step == 0 {
            return Err(AppError::ParamError(format!("cron 步长为 0: {part}")));
        }
        let (lo, hi) = if range == "*" {
            (min, max)
        } else if let Some((a, b)) = range.split_once('-') {
            let a = a
                .parse::<u32>()
                .map_err(|_| AppError::ParamError(format!("cron 字段非法: {part}")))?;
            let b = b
                .parse::<u32>()
                .map_err(|_| AppError::ParamError(format!("cron 字段非法: {part}")))?;
            (a, b)
        } else {
            let v = range
                .parse::<u32>()
                .map_err(|_| AppError::ParamError(format!("cron 字段非法: {part}")))?;
            (v, v)
        };
        if lo < min || hi > max || lo > hi {
            return Err(AppError::ParamError(format!("cron 字段越界: {part}")));
        }
        let mut v = lo;
        while v <= hi {
            out.insert(v);
            v += step;
        }
    }
    Ok(out.into_iter().collect())
}

fn normalize_dow(field: &str) -> AppResult<Vec<u32>> {
    // 0 和 7 都是周日；内部统一 0..=6（0=周日）
    let mut vals: Vec<u32> = parse_field(field, 0, 7)?
        .into_iter()
        .map(|v| v % 7)
        .collect();
    vals.sort_unstable();
    vals.dedup();
    Ok(vals)
}

/// cron 表达式的下一次触发（毫秒）；本地时区；找不到（上限一年）返回 None。
pub fn cron_next(expr: &str, now_ms: i64) -> Option<i64> {
    let parts: Vec<&str> = expr.split_whitespace().collect();
    if parts.len() != 5 {
        return None;
    }
    let (mins, hours, doms, mons, dows) = match (
        parse_field(parts[0], 0, 59),
        parse_field(parts[1], 0, 23),
        parse_field(parts[2], 1, 31),
        parse_field(parts[3], 1, 12),
        normalize_dow(parts[4]),
    ) {
        (Ok(a), Ok(b), Ok(c), Ok(d), Ok(e)) => (a, b, c, d, e),
        _ => return None,
    };
    // 标准语义：日与周都受限时，任一命中即触发
    let dom_restricted = parts[2] != "*";
    let dow_restricted = parts[4] != "*";

    use chrono::{Datelike, Local, TimeZone, Timelike};
    let mut t = Local
        .timestamp_millis_opt(now_ms)
        .single()?
        .with_second(0)
        .and_then(|t| t.with_nanosecond(0))
        .and_then(|t| t.checked_add_signed(chrono::Duration::minutes(1)))?;
    let horizon = t + chrono::Duration::days(366);
    while t < horizon {
        let dow_ok = dows.contains(&t.weekday().num_days_from_sunday());
        let dom_ok = doms.contains(&t.day());
        let day_ok = match (dom_restricted, dow_restricted) {
            (true, true) => dom_ok || dow_ok,
            (true, false) => dom_ok,
            (false, true) => dow_ok,
            (false, false) => true,
        };
        if mons.contains(&t.month())
            && day_ok
            && hours.contains(&t.hour())
            && mins.contains(&t.minute())
        {
            return Some(t.timestamp_millis());
        }
        t = t.checked_add_signed(chrono::Duration::minutes(1))?;
    }
    None
}

#[cfg(test)]
mod cron_tests {
    use super::*;
    use crate::testutil::tmp_db;

    #[test]
    fn field_parser_sets_and_steps() {
        assert_eq!(parse_field("*/15", 0, 59).unwrap(), vec![0, 15, 30, 45]);
        assert_eq!(parse_field("1-5", 0, 59).unwrap(), vec![1, 2, 3, 4, 5]);
        assert_eq!(parse_field("9,18", 0, 23).unwrap(), vec![9, 18]);
        assert!(parse_field("60", 0, 59).is_err());
        assert!(parse_field("*/0", 0, 59).is_err());
    }

    #[test]
    fn dow_normalizes_7_to_0() {
        assert_eq!(normalize_dow("7").unwrap(), vec![0]);
        assert_eq!(normalize_dow("0,7").unwrap(), vec![0]);
        assert_eq!(normalize_dow("1-3").unwrap(), vec![1, 2, 3]);
    }

    #[test]
    fn every_and_at_next_run() {
        let now = 1_000_000_000_000;
        assert_eq!(
            compute_next_run("every", None, Some(60_000), None, now).unwrap(),
            Some(now + 60_000)
        );
        assert_eq!(
            compute_next_run("at", Some(now + 5_000), None, None, now).unwrap(),
            Some(now + 5_000)
        );
        assert_eq!(
            compute_next_run("at", Some(now - 5_000), None, None, now).unwrap(),
            None
        );
        assert!(compute_next_run("bogus", None, None, None, now).is_err());
    }

    #[test]
    fn cron_next_matches_wall_clock() {
        // 用已知本地时间构造：取「下一个分钟」，然后找 "* * * * *" 应该在下一分钟
        use chrono::Local;
        let now_ms = Local::now().timestamp_millis();
        let got = cron_next("* * * * *", now_ms).unwrap();
        assert!(got > now_ms && got - now_ms <= 60_000);
        // 非法表达式
        assert_eq!(cron_next("not a cron", now_ms), None);
        assert_eq!(cron_next("99 99 * * *", now_ms), None);
    }

    #[test]
    fn store_create_due_mark_run() {
        let (_p, db) = tmp_db("cron");
        let store = CronStore::new(db);
        let now = Db::now_ms();
        let job = store
            .create(
                "日报",
                "group:g1",
                "u1",
                "every",
                None,
                Some(3_600_000),
                None,
                "跑日报",
            )
            .unwrap();
        assert!(job.id.starts_with("cron-"));
        assert!(job.next_run_ms >= now);
        assert_eq!(store.list(Some("group:g1")).len(), 1);
        assert_eq!(store.list(None).len(), 1);

        // 未到点不返回
        let future = store
            .create(
                "未来",
                "group:g1",
                "u1",
                "at",
                Some(now + 999_999_999),
                None,
                None,
                "hi",
            )
            .unwrap();
        assert!(store.due(now).iter().all(|j| j.id != future.id));
        // 到点返回（at 设在未来 60s，再按该时刻之后查询）
        let due_at = now + 60_000;
        let duejob = store
            .create(
                "到点",
                "group:g1",
                "u1",
                "at",
                Some(due_at),
                None,
                None,
                "hi",
            )
            .expect("一次性任务必须能建（at 设在未来）");
        // at 用未来 60s 判定「到点」，避免 now+5 被测试耗时吃掉的偶发抖动
        assert_eq!(
            store
                .due(due_at + 1)
                .iter()
                .filter(|j| j.id == duejob.id)
                .count(),
            1
        );

        // 标记运行：every 推进 next_run；at 停用
        store.mark_run(&job.id, now, Some(now + 3_600_000));
        let j = store.get(&job.id).unwrap();
        assert_eq!(j.run_count, 1);
        assert!(j.enabled);
        assert_eq!(j.next_run_ms, now + 3_600_000);
        store.mark_run(&duejob.id, now, None);
        assert!(!store.get(&duejob.id).unwrap().enabled);

        // 保护名
        assert!(CronStore::is_protected("heartbeat"));
        // 删除
        store.delete(&job.id).unwrap();
        assert!(store.get(&job.id).is_none());
        assert!(store.delete(&job.id).is_err());
    }

    #[test]
    fn claim_due_is_one_shot_per_due_point() {
        let (_p, db) = tmp_db("cron_claim");
        let store = CronStore::new(db);
        let now = Db::now_ms();
        // every 60s：next_run = now+60s，模拟「到点时水位推进一整天」的 cron 行为
        let job = store
            .create(
                "巡检",
                "c2c:u1",
                "u1",
                "every",
                None,
                Some(60_000),
                None,
                "跑巡检",
            )
            .unwrap();
        let due_at = job.next_run_ms;
        // 到点：占位成功一次，并把水位推进到下一次
        assert!(store.claim_due(&job.id, due_at, Some(due_at + 86_400_000)));
        let j = store.get(&job.id).unwrap();
        assert_eq!(j.run_count, 1);
        assert_eq!(j.next_run_ms, due_at + 86_400_000);
        // 同一到点再占位失败（30s tick 的重复派发被挡住）
        assert!(!store.claim_due(&job.id, due_at, Some(due_at + 86_400_000)));
        assert_eq!(store.get(&job.id).unwrap().run_count, 1);
        // 未到点也不占
        assert!(!store.claim_due(&job.id, due_at + 1_000, Some(due_at + 86_400_000)));
        // 新到点可以再占
        assert!(store.claim_due(
            &job.id,
            due_at + 86_400_000,
            Some(due_at + 2 * 86_400_000)
        ));
        assert_eq!(store.get(&job.id).unwrap().run_count, 2);
        // 一次性任务占位即停用
        let at = store
            .create(
                "一次性",
                "c2c:u1",
                "u1",
                "at",
                Some(now + 5_000),
                None,
                None,
                "hi",
            )
            .unwrap();
        assert!(store.claim_due(&at.id, now + 5_000, None));
        assert!(!store.get(&at.id).unwrap().enabled);
        assert!(!store.claim_due(&at.id, now + 5_000, None), "停用后不再占位");
    }

    #[test]
    fn purge_duplicate_heartbeat_keeps_canonical_only() {
        let (_p, db) = tmp_db("cron_hb");
        let store = CronStore::new(db);
        // 遗留重复（旧版按生成 id 建，name 都是 heartbeat）
        for _ in 0..3 {
            store
                .create(
                    "heartbeat",
                    "",
                    "system",
                    "every",
                    None,
                    Some(1_800_000),
                    None,
                    "",
                )
                .unwrap();
        }
        // 现行规范条目（id=heartbeat）
        let canon = store
            .create(
                "heartbeat",
                "",
                "system",
                "every",
                None,
                Some(1_800_000),
                None,
                "",
            )
            .unwrap();
        // 手工把规范条目的 id 挪成 'heartbeat'（create 用生成 id，装配层用 get("heartbeat")）
        store
            .db
            .lock()
            .execute(
                "UPDATE cron_jobs SET id='heartbeat' WHERE id=?1",
                params![canon.id],
            )
            .unwrap();
        assert_eq!(store.purge_duplicate_heartbeat(), 3);
        let left = store.list(None);
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].id, "heartbeat");
        assert_eq!(store.purge_duplicate_heartbeat(), 0, "幂等");
    }
}
