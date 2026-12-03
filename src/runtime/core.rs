//! `Runtime` 定义与构造：共享状态装配（db/api/registry/llm 与私有组件）。
use super::*;

pub struct Runtime {
    pub cfg: Arc<HotCfg>,
    pub db: Arc<Db>,
    pub api: Arc<QqApi>,
    pub reg: Arc<Registry>,
    pub llm: Arc<LlmClient>,
    pub(super) embedder: Arc<Embedder>,
    pub(super) skills: crate::skills::SkillsCfg,
    /// Write/Irreversible 工具的待确认队列（conv+user 维度，TTL 1h，群被动窗口 60min）。
    pub(super) pending: Arc<PendingConfirms>,
    /// 永久授权表（「永久允许」按钮写入；命中即跳过确认钩子）。
    pub(super) grants: Arc<ConfirmGrants>,
    /// 确认提示发送器（用 api 组装，execute 里 tokio::spawn 调用）。
    pub(super) confirm_sender: ConfirmSender,
    /// 多 Agent 信封/任务总线（SQLite），self_name="supervisor"。
    pub(super) sup: Arc<Supervisor>,
}

impl Runtime {
    /// 取当前配置快照（热重载在此生效：每条消息/每个节拍都重新取）
    pub(super) fn cfg(&self) -> Arc<Config> {
        self.cfg.get()
    }

    /// 每轮重新扫描技能目录（目录制）：改文件/加目录下一轮即生效，无需重启。
    pub(super) fn skill_set(&self) -> crate::skills::SkillSet {
        crate::skills::SkillSet::load(&self.skills)
    }

    /// 装配：LLM 客户端、防护、内置五件套、MCP 池接入。
    pub async fn new(hot: Arc<HotCfg>, db: Arc<Db>, api: Arc<QqApi>) -> AppResult<Arc<Self>> {
        let cfg = hot.get();
        let llm = Arc::new(LlmClient::new(&cfg.llm));
        let embedder = Arc::new(Embedder::from_cfg(&cfg.llm));

        let mut reg = Registry::new(&cfg.guard, cfg.agent.max_read_concurrency);
        // 多 Agent 总线：主 Agent 名固定 "supervisor"，子 Agent 经 worker 循环执行
        let sup = Arc::new(Supervisor::new(db.clone(), "supervisor"));
        // 内置工具 + MCP 接入集中在 tools::builtin（新增工具只改那里）
        tools::builtin::register_all(
            &mut reg,
            &tools::builtin::BuiltinDeps {
                db: db.clone(),
                embedder: embedder.clone(),
                cfg: cfg.clone(),
                api: api.clone(),
                supervisor: sup.clone(),
            },
        )
        .await?;

        let pending = Arc::new(PendingConfirms::new());
        let grants = Arc::new(ConfirmGrants::new(db.clone()));

        // MCP 服务器前缀快照：确认卡片据此给出「整台服务器一次允许」入口，
        // 一台服务器几十个工具不必逐个点（前缀授权覆盖 Write 与 Irreversible）。
        let mcp_prefixes = reg.mcp_prefix_snapshot();
        let confirm_sender: ConfirmSender = {
            let api = api.clone();
            let mcp_prefixes = mcp_prefixes.clone();
            Arc::new(move |conv, msg_id, tool, token| {
                let api = api.clone();
                let mcp_prefixes = mcp_prefixes.clone();
                Box::pin(async move {
                    let server_prefix = mcp_prefixes
                        .iter()
                        .filter(|(p, _)| tool.starts_with(p))
                        .max_by_key(|(p, _)| p.len())
                        .map(|(p, _)| p.clone());
                    let text = match &server_prefix {
                        Some(p) => format!(
                            "⚠️ 工具 {tool} 需要确认（属于 {p}* 服务器）：\n回复「confirm {token}」执行一次｜「grant {p}」一次允许这台服务器的全部工具｜「cancel」取消（1 小时内有效）"
                        ),
                        None if tool == "file_access" => format!(
                            "⚠️ 工具访问 sandbox 外路径被拦截：\n回复「confirm {token}」放行（1 小时内同类访问不再询问）｜「grant file_access」永久放行｜「cancel」取消"
                        ),
                        None => format!(
                            "⚠️ 工具 {tool} 需要你确认后才会执行：\n回复「confirm {token}」执行，回复「grant {tool}」永久允许，回复「cancel」取消（1 小时内有效）"
                        ),
                    };
                    // 按钮回调数据走 INTERACTION_CREATE → 虚拟文本消息 → 4.5 步短路链。
                    let mut grant_buttons = vec![serde_json::json!({
                        "id": "btn_grant",
                        "render_data": {"label": format!("➕ 永久允许 {tool}"), "visited_label": "已永久允许", "style": 0},
                        "action": {"type": 2, "permission": {"type": 2}, "data": format!("grant {tool}"), "unsupport_tips": "请回复 grant"}
                    })];
                    if let Some(p) = &server_prefix {
                        grant_buttons.push(serde_json::json!({
                            "id": "btn_grant_srv",
                            "render_data": {"label": "➕ 允许整台服务器", "visited_label": "已允许整台", "style": 0},
                            "action": {"type": 2, "permission": {"type": 2}, "data": format!("grant {p}"), "unsupport_tips": "请回复 grant"}
                        }));
                    }
                    let kb = serde_json::json!({
                        "content": {"rows": [
                            {"buttons": [
                                {"id": "btn_confirm", "render_data": {"label": "✅ 本次执行", "visited_label": "已执行", "style": 1},
                                 "action": {"type": 2, "permission": {"type": 2}, "data": format!("confirm {token}"), "unsupport_tips": "请回复 confirm"}},
                                {"id": "btn_cancel", "render_data": {"label": "⛔ 取消", "visited_label": "已取消", "style": 0},
                                 "action": {"type": 2, "permission": {"type": 2}, "data": "cancel", "unsupport_tips": "请回复 cancel"}}
                            ]},
                            {"buttons": grant_buttons}
                        ]}
                    });
                    let _ = crate::qq::send::send_with_keyboard(
                        &api,
                        &conv,
                        &msg_id,
                        &text,
                        true,
                        Some(&kb),
                    )
                    .await;
                })
            })
        };

        // heartbeat：受保护的常驻 cron 任务（nanobot gateway.heartbeat 同款）。
        // heartbeat_minutes>0 时 upsert（重启不重复建，间隔可热调）；
        // 0=禁用且若之前存在则停用。遗留的重复 heartbeat（旧版按生成 id 建）
        // 一次性回收——同名的只留 id='heartbeat' 这一条。
        {
            let store = crate::cron::CronStore::new(db.clone());
            let hb_minutes = cfg.agent.heartbeat_minutes;
            match store.get("heartbeat") {
                Some(_) => {
                    let _ = store.set_enabled("heartbeat", hb_minutes > 0);
                }
                None => {
                    if hb_minutes > 0 {
                        let _ = store.create(
                            "heartbeat",
                            "",
                            "system",
                            "every",
                            None,
                            Some((hb_minutes * 60_000) as i64),
                            None,
                            "",
                        );
                    }
                }
            }
            let purged = store.purge_duplicate_heartbeat();
            if purged > 0 {
                tracing::info!(removed = purged, "已清除遗留的重复 heartbeat 任务");
            }
        }

        Ok(Arc::new(Self {
            cfg: hot,
            db,
            api,
            reg: Arc::new(reg),
            llm,
            embedder,
            skills: crate::skills::SkillsCfg {
                workspace: cfg.skills.dir.clone(),
                builtin: cfg.skills.builtin_dir.clone(),
                disabled: cfg.agent.disabled_skills.clone(),
                check_requirements: cfg.skills.check_requirements,
            },
            pending,
            grants,
            confirm_sender,
            sup,
        }))
    }
}
