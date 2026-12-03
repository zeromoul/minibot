//! 定时任务与 heartbeat 巡检（nanobot cron 同款）。
use super::*;

impl Runtime {
    // ============ 定时任务与 heartbeat（nanobot cron 同款） ============
    // ============ 定时任务与 heartbeat（nanobot cron 同款） ============
    /// 调度循环：每 30s 扫描到期 cron 任务，逐个 spawn 执行（互不阻塞）。
    pub async fn cron_loop(self: Arc<Self>) {
        let mut tick = tokio::time::interval(std::time::Duration::from_secs(30));
        loop {
            tick.tick().await;
            let now = Db::now_ms();
            let store = crate::cron::CronStore::new(self.db.clone());
            for job in store.due(now) {
                let rt = self.clone();
                tokio::spawn(async move {
                    if let Err(e) = rt.run_cron_job(job).await {
                        tracing::error!("cron job 执行失败: {e}");
                    }
                });
            }
        }
    }

    /// 占位 → 执行（heartbeat 特殊路由）。水位在派发前推进（claim_due CAS），
    /// 同一到点不会被下一个 30s tick 重复派发；执行失败不回滚水位（与
    /// 「跑完 mark_run」时代一致的失败语义：错过等下次）。
    pub(super) async fn run_cron_job(&self, job: crate::cron::CronJob) -> AppResult<()> {
        let now = Db::now_ms();
        let next = crate::cron::compute_next_run(
            &job.kind,
            job.at_ms,
            job.every_ms,
            job.cron_expr.as_deref(),
            now,
        )?;
        let store = crate::cron::CronStore::new(self.db.clone());
        if !store.claim_due(&job.id, now, next) {
            tracing::debug!(job = %job.name, id = %job.id, "cron 已被并发占位，跳过本次派发");
            return Ok(());
        }
        if crate::cron::CronStore::is_protected(&job.name) {
            self.run_heartbeat().await
        } else {
            self.run_cron_turn(&job).await
        }
    }

    /// 普通定时任务：message 作为一轮 agent 任务执行，结果主动回投创建会话。
    pub(super) async fn run_cron_turn(&self, job: &crate::cron::CronJob) -> AppResult<()> {
        if job.conv_id.is_empty() {
            return Ok(()); // 无投递目标的异常行，跳过
        }
        let msg_id = format!("cron-{}-{}", job.id, Db::now_ms());
        let trace_id = format!("cron-{}", job.id);
        let mem_text = self.recall_text(&job.message, &job.conv_id).await;
        let answer = self
            .direct_reply(
                &job.message,
                &job.conv_id,
                &trace_id,
                &mem_text,
                vec![],
                &msg_id,
                &job.user_id,
                crate::persona::PersonaKind::Main,
            )
            .await?;
        crate::context::shortterm::append_short_term(
            &self.db,
            &job.conv_id,
            "user",
            &job.message,
            &msg_id,
        )?;
        crate::context::shortterm::append_short_term(
            &self.db,
            &job.conv_id,
            "assistant",
            &answer,
            "",
        )?;
        // 主动发送：msg_id 传空 = 不走被动窗口（受平台频控约束）
        self.deliver(&job.conv_id, "", &answer).await?;
        tracing::info!(job = %job.name, conv = %job.conv_id, answer = %crate::logging::truncate(&answer, 200), "cron 任务完成");
        Ok(())
    }

    /// heartbeat 巡检（nanobot 同款）：读 HEARTBEAT.md Active Tasks →
    /// 有任务才跑 → 评估「是否值得通知」→ 值得才投递最近活跃会话。
    /// 评估失败 fail-closed（静默），避免巡检噪声刷屏。
    pub(super) async fn run_heartbeat(&self) -> AppResult<()> {
        let hb_file = self.cfg().agent.heartbeat_file.clone();
        let path = std::path::Path::new(&hb_file);
        let Ok(content) = std::fs::read_to_string(path) else {
            return Ok(()); // 无文件 = 无巡检任务
        };
        let active = content
            .split("## Active Tasks")
            .nth(1)
            .map(|s| s.trim())
            .unwrap_or("");
        if active.is_empty() {
            return Ok(());
        }
        // 目标：最近活跃的真实会话（排除 cron/heartbeat 自身伪会话）
        let target: Option<String> = {
            let conn = self.db.lock();
            conn.query_row(
                "SELECT conv_id FROM short_term_log \
                 WHERE role='user' AND conv_id NOT LIKE 'cron:%' \
                 GROUP BY conv_id ORDER BY MAX(ts) DESC LIMIT 1",
                [],
                |r| r.get(0),
            )
            .ok()
        };
        let Some(target) = target else { return Ok(()) };

        // 伪会话内跑一轮评估：该通知吗？
        let now = Db::now_ms();
        let _msg_id = format!("hb-{now}");
        let prompt = format!(
            "你正在执行周期巡检任务（HEARTBEAT.md）。\n\n## Active Tasks\n{active}\n\n\
             请判断：巡检结果是否值得主动通知用户（有新进展/异常/需要动作才通知；\
             一切正常、无事发生则不通知）。只输出一个 JSON 对象：{{\"notify\": true/false, \"reason\": \"一句话理由\"}}"
        );
        let reply = match self.llm.complete_small(&prompt).await {
            Ok(r) => r,
            Err(e) => {
                tracing::warn!("heartbeat 评估失败(fail-closed 静默): {e}");
                return Ok(());
            }
        };
        let notify = serde_json::from_str::<serde_json::Value>(&reply)
            .ok()
            .and_then(|v| v.get("notify").and_then(|b| b.as_bool()))
            .unwrap_or(false); // fail-closed
        if notify {
            self.deliver(&target, "", &reply).await?;
            tracing::info!(target = %target, "heartbeat 通知已投递");
        } else {
            tracing::debug!(reason = %crate::logging::truncate(&reply, 120), "heartbeat 判定无需通知");
        }
        crate::context::shortterm::append_short_term(
            &self.db,
            "cron:heartbeat",
            "assistant",
            &reply,
            "",
        )
        .ok();
        Ok(())
    }
}
