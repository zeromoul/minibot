//! 子 Agent worker 执行循环：拉取 TaskAssign 信封 → 限权执行 → 回传 TaskResult。
use super::*;

impl Runtime {
    // 子 Agent 执行循环（每实例一个，worker-{1..N} 并行）：每 2s 拉一次自己信箱，
    // 逐个执行 TaskAssign；CAS 占坑保证同一任务只被一个 worker 领走。
    // 中断语义：interrupt_cascade 已把任务翻 Cancelled，worker 启动前 CAS 检查终态即跳过。
    pub async fn subagent_worker_loop(self: Arc<Self>, worker: String) {
        info!("子 Agent worker 循环启动（worker={worker}）");
        loop {
            tokio::time::sleep(WORKER_POLL).await;
            let envelopes = match self.sup.store.fetch_inbox(&worker, 2) {
                Ok(v) => v,
                Err(e) => {
                    warn!("worker fetch_inbox 失败: {e}");
                    continue;
                }
            };
            for env in envelopes {
                if env.kind != EnvelopeKind::TaskAssign {
                    continue;
                }
                if let Err(e) = self.worker_task_step(&env, &worker).await {
                    error!("worker 执行任务失败: {e}（msg_id={}）", env.msg_id);
                }
            }
        }
    }

    /// 执行单个 TaskAssign：CAS 占坑 Running → 限权跑 planner → Completed/Failed + 回信。
    pub(super) async fn worker_task_step(
        &self,
        env: &AgentEnvelope,
        worker: &str,
    ) -> AppResult<()> {
        // msg_id = "m-{task_key}-{ts}"：剥前缀与尾时间戳还原 task_key
        let raw = env.msg_id.trim_start_matches("m-");
        let task_key = raw.rsplit_once('-').map(|(k, _)| k).unwrap_or(raw);
        let Some((rev, status, _)) = self.sup.store.get_task(task_key)? else {
            return Ok(());
        };
        if status.is_terminal() {
            return Ok(());
        }
        // CAS 占坑：抢占失败说明已被中断/重派，直接放弃
        let lease = Db::now_ms() + crate::agent::LEASE_TTL.as_millis() as i64;
        if !self.sup.store.transition(
            task_key,
            rev,
            TaskStatus::Running,
            Some(worker),
            Some(lease),
            None,
        )? {
            info!("worker 任务 {task_key} 占坑失败（已被中断或重派），跳过");
            return Ok(());
        }
        // 心跳续租：任务执行超过 LEASE_TTL(30s) 也不会被 reap_orphans 误判孤儿。
        // 续租失败（任务被中断/终结）即停止 ticker。
        let hb_store = self.sup.store.clone();
        let hb_key = task_key.to_string();
        let hb_owner = worker.to_string();
        let hb = tokio::spawn(async move {
            let mut tick = tokio::time::interval(crate::agent::HEARTBEAT_EVERY);
            loop {
                tick.tick().await;
                if !matches!(hb_store.renew_lease(&hb_key, &hb_owner), Ok(true)) {
                    break;
                }
            }
        });
        let payload: DispatchPayload = serde_json::from_value(env.payload.clone())
            .map_err(|e| AppError::ParamError(format!("DispatchPayload 解析: {e}")))?;
        // 默认工具集 = 全集 − ADMIN_ONLY（防递归派生/越权）；payload 显式白名单优先
        let allow = if payload.tool_allowlist.is_empty() {
            self.reg
                .list()
                .into_iter()
                .filter(|d| !crate::guard::policy::is_admin_only(&d.name))
                .map(|d| d.name.clone())
                .collect()
        } else {
            payload.tool_allowlist.clone()
        };
        let started = std::time::Instant::now();
        let home = crate::service::home();
        let role = payload
            .persona
            .as_deref()
            .and_then(|name| crate::persona::load_named(&home, name))
            .or_else(|| crate::persona::worker_style(&home));
        let result = self
            .run_planner(
                &payload.goal,
                &env.conversation_id,
                worker,
                &env.msg_id,
                &env.trace_id,
                Some(allow),
                role,
            )
            .await;
        let elapsed_ms = started.elapsed().as_millis() as u64;
        hb.abort();
        match result {
            Ok(answer) => {
                let (rev2, _, _) = self
                    .sup
                    .store
                    .get_task(task_key)?
                    .ok_or_else(|| AppError::Fatal("task vanished".into()))?;
                let tr = TaskResult {
                    task_key: task_key.to_string(),
                    status: TaskStatus::Completed,
                    result_summary: answer.chars().take(2000).collect(),
                    artifacts: vec![],
                    evidence: vec![format!("elapsed_ms={elapsed_ms}")],
                    next_suggestions: vec![],
                };
                let _ = self.sup.store.transition(
                    task_key,
                    rev2,
                    TaskStatus::Completed,
                    Some(worker),
                    None,
                    Some(&tr),
                );
                let done_env = AgentEnvelope {
                    msg_id: format!("r-{}-{}", task_key, Db::now_ms()),
                    conversation_id: env.conversation_id.clone(),
                    trace_id: env.trace_id.clone(),
                    from: worker.to_string(),
                    to: self.sup.self_name.clone(),
                    kind: EnvelopeKind::TaskResult,
                    payload: serde_json::to_value(&tr).map_err(AppError::Json)?,
                    ttl_ms: None,
                };
                self.sup.store.post_envelope(&done_env)?;
                info!(
                    task = %task_key,
                    ms = elapsed_ms,
                    "子任务完成"
                );
            }
            Err(e) => {
                let (rev2, _, _) = self
                    .sup
                    .store
                    .get_task(task_key)?
                    .ok_or_else(|| AppError::Fatal("task vanished".into()))?;
                let tr = TaskResult {
                    task_key: task_key.to_string(),
                    status: TaskStatus::Failed,
                    result_summary: format!("执行失败: {e}"),
                    artifacts: vec![],
                    evidence: vec![format!("elapsed_ms={elapsed_ms}")],
                    next_suggestions: vec![],
                };
                let _ = self.sup.store.transition(
                    task_key,
                    rev2,
                    TaskStatus::Failed,
                    Some(worker),
                    None,
                    Some(&tr),
                );
                let fail_env = AgentEnvelope {
                    msg_id: format!("r-{}-{}", task_key, Db::now_ms()),
                    conversation_id: env.conversation_id.clone(),
                    trace_id: env.trace_id.clone(),
                    from: worker.to_string(),
                    to: self.sup.self_name.clone(),
                    kind: EnvelopeKind::TaskResult,
                    payload: serde_json::to_value(&tr).map_err(AppError::Json)?,
                    ttl_ms: None,
                };
                self.sup.store.post_envelope(&fail_env)?;
                warn!(task = %task_key, err = %e, "子任务失败");
            }
        }
        Ok(())
    }
}
