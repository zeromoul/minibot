//! 工具执行器：把 Registry 的 dispatch 适配成 planner 的 `ToolExecutor`。
use super::*;

pub(super) struct RuntimeExecutor {
    pub(super) reg: Arc<Registry>,
    pub(super) db: Arc<Db>,
    pub(super) cfg: Arc<Config>,
    pub(super) pending: Arc<PendingConfirms>,
    pub(super) grants: Arc<ConfirmGrants>,
    pub(super) confirm_sender: ConfirmSender,
    /// Some(list) = 强制按该白名单放行（子 Agent worker 用 DispatchPayload.tool_allowlist）；
    /// None = 按角色计算（admin 全集 / 非 admin 剔除 ADMIN_ONLY_TOOLS）。
    pub(super) allow_override: Option<Vec<String>>,
}

impl ToolExecutor for RuntimeExecutor {
    fn execute(
        &self,
        tool: &str,
        args_json: &str,
        ctx: &ToolCtx,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = AppResult<String>> + Send + '_>> {
        let tool = tool.to_string();
        let args_json = args_json.to_string();
        let ctx = ctx.clone();
        Box::pin(async move {
            let mut args: Value = serde_json::from_str(&args_json)
                .map_err(|e| AppError::ParamError(format!("args json: {e}")))?;
            // 注入会话上下文（cron 等会话级工具用；对其他工具是无害多余键）
            if let Value::Object(m) = &mut args {
                m.insert("conv_id".into(), Value::String(ctx.conversation_id.clone()));
                m.insert("user_id".into(), Value::String(ctx.user_openid.clone()));
            }
            let trace_id = format!("{}-{}", ctx.session_id, ctx.msg_id);
            // 快照一次：同一次工具调用内配置保持一致（不会被并发热重载切半）
            let cfg = self.cfg.clone();
            let allow = match &self.allow_override {
                Some(list) => list.clone(),
                None => crate::guard::policy::allow_for(&cfg, &self.reg, &ctx.user_openid),
            };
            // Write/Irreversible 工具 → 注册待确认项 + 发 QQ 确认卡片；
            // dispatch 确认钩子返回 false 后以 AWAIT_CONFIRM 标记返回。
            // 永久授权命中（grants 表）→ 跳过钩子直接执行。
            // 只读（含 MCP readOnlyHint / allow_tools 命中）永不确认；
            // 其余（含 destructiveHint 标记的 Irreversible）命中显式授权
            // （单工具 / 前缀 / 整台服务器 / grant all）即放行——
            // 用户点过「永久允许」代表知情，破坏性操作不再每次弹卡。
            let granted = self.grants.is_granted_at(
                &ctx.msg_id,
                &ctx.conversation_id,
                &ctx.user_openid,
                &tool,
            );
            let needs_confirm =
                crate::confirm::needs_confirm_for(self.reg.side_effect_of(&tool), granted)
                    && !crate::guard::policy::is_approval_free(&tool);
            let hook: Option<ConfirmClosure> = if needs_confirm {
                let pending = self.pending.clone();
                let conv = ctx.conversation_id.clone();
                let user = ctx.user_openid.clone();
                let tid = trace_id.clone();
                let mid = ctx.msg_id.clone();
                let sender = self.confirm_sender.clone();
                Some(Box::new(move |t: &str, a: &str| {
                    let args_v: Value = serde_json::from_str(a).unwrap_or(Value::Null);
                    let token = pending.register(&conv, &user, t, args_v, &tid, &mid, Db::now_ms());
                    let sender = sender.clone();
                    let (conv2, mid2, t2, token2) =
                        (conv.clone(), mid.clone(), t.to_string(), token.clone());
                    tokio::spawn(async move {
                        sender(conv2, mid2, t2, token2).await;
                    });
                    Ok(false)
                }))
            } else {
                None
            };
            let hook_ref = hook.as_deref();
            // 越界确认需要原始 args（dispatch 会 move 走），先留一份
            let args_for_boundary = args.clone();
            let v = match self
                .reg
                .dispatch(
                    &tool,
                    args,
                    "main",
                    &trace_id,
                    Some(&ctx.msg_id),
                    &cfg,
                    &self.db,
                    &allow,
                    hook_ref,
                )
                .await
            {
                Ok(v) => v,
                Err(AppError::GuardDeny(e)) if e.starts_with("用户未确认") => {
                    return Err(AppError::GuardDeny(format!("AWAIT_CONFIRM:{tool}")));
                }
                Err(AppError::GuardDeny(e)) if e.contains("路径越界") => {
                    // 路径越界自动弹卡：pending 里记原工具与参数，虚拟工具名 file_access。
                    let mut boundary_args = args_for_boundary;
                    if let Value::Object(m) = &mut boundary_args {
                        m.insert("__boundary_tool".into(), Value::String(tool.clone()));
                    }
                    let token = self.pending.register(
                        &ctx.conversation_id,
                        &ctx.user_openid,
                        "file_access",
                        boundary_args,
                        &trace_id,
                        &ctx.msg_id,
                        Db::now_ms(),
                    );
                    (self.confirm_sender)(
                        ctx.conversation_id.clone(),
                        ctx.msg_id.clone(),
                        "file_access".into(),
                        token,
                    )
                    .await;
                    return Err(AppError::GuardDeny("AWAIT_CONFIRM:file_access".into()));
                }
                Err(e) => return Err(e),
            };
            Ok(match v {
                Value::String(s) => s,
                other => other.to_string(),
            })
        })
    }

    fn list_tools(&self) -> Vec<String> {
        self.reg.list().iter().map(|d| d.name.clone()).collect()
    }
}
