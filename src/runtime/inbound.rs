//! 入站事件处理：去重 → 确认/授权短路 → 附件/图片 → 直答或 planner。
use super::*;

/// 失败通知的每会话限频（网络故障/模型超时会连着来一串失败，别刷屏）。
static LAST_FAIL_NOTICE: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<String, std::time::Instant>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));
const FAIL_NOTICE_COOLDOWN: Duration = Duration::from_secs(120);

impl Runtime {
    /// 单事件入口（main 侧并发控制在 EVENT_CONCURRENCY）。
    /// 处理失败时给用户一条简短回执（限频），不再只有日志没有下文——
    /// 实测模型超时/DNS 故障窗口里用户连发多条全部石沉大海。
    pub async fn handle_event(&self, ev: QqEvent) {
        if let Err(e) = self.handle_event_inner(&ev).await {
            error!("事件处理失败: {e}（event={}）", ev.id);
            self.notify_turn_failure(&ev, &e.to_string()).await;
        }
    }

    /// 失败回执：解析出会话就发一条「这轮没答上来」，每会话 120s 最多一条；
    /// 发送本身失败则静默（故障窗口里再发也是失败）。
    async fn notify_turn_failure(&self, ev: &QqEvent, why: &str) {
        let conv_id = match ev.t.as_str() {
            "GROUP_AT_MESSAGE_CREATE" | "GROUP_MESSAGE_CREATE" => ev
                .d
                .get("group_openid")
                .and_then(|v| v.as_str())
                .map(|g| format!("group:{g}")),
            "C2C_MESSAGE_CREATE" => ev
                .d
                .get("user_openid")
                .and_then(|v| v.as_str())
                .or_else(|| ev.d.pointer("/author/id").and_then(|v| v.as_str()))
                .map(|u| format!("c2c:{u}")),
            _ => None,
        };
        let Some(conv_id) = conv_id else { return };
        {
            let mut m = LAST_FAIL_NOTICE.lock().unwrap();
            if let Some(t) = m.get(&conv_id)
                && t.elapsed() < FAIL_NOTICE_COOLDOWN
            {
                return;
            }
            m.insert(conv_id.clone(), std::time::Instant::now());
        }
        let text = format!(
            "⌛ 这轮处理失败了：{}\n模型或网络暂时不可用，稍后重发这条消息即可。",
            crate::logging::truncate(why, 120)
        );
        if let Err(e) = self.deliver(&conv_id, "", &text).await {
            tracing::debug!(conv = %conv_id, err = %e, "失败通知发送失败（静默）");
        }
    }

    pub(super) async fn handle_event_inner(&self, ev: &QqEvent) -> AppResult<()> {
        // 0) 互动事件（按钮点击/快捷菜单/反馈等）：回应 + 回调数据进文本流水线
        if ev.t == "INTERACTION_CREATE" {
            return Box::pin(self.handle_interaction(ev)).await;
        }
        // 1) 只处理群 AT / C2C 事件，解析会话键
        // 群消息全量模式 GROUP_MESSAGE_CREATE：与 @ 模式同 intents 位（1<<25），
        // 但需在 q.qq.com 平台单独申请白名单后才收到该事件；payload 结构与 @ 模式一致。
        let (conv_id, user_openid) = match ev.t.as_str() {
            "GROUP_AT_MESSAGE_CREATE" | "GROUP_MESSAGE_CREATE" => {
                let gid =
                    ev.d.get("group_openid")
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                let uid =
                    ev.d.pointer("/author/id")
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                (format!("group:{gid}"), uid.to_string())
            }
            "C2C_MESSAGE_CREATE" => {
                let uid =
                    ev.d.get("user_openid")
                        .and_then(|v| v.as_str())
                        .or_else(|| ev.d.pointer("/author/id").and_then(|v| v.as_str()))
                        .unwrap_or("");
                (format!("c2c:{uid}"), uid.to_string())
            }
            _ => return Ok(()),
        };

        // 2) 事件级去重（QQ 可能对同一事件重发）
        let dedup_key = if ev.id.is_empty() {
            ev.msg_id.clone()
        } else {
            ev.id.clone()
        };
        if !dedup_key.is_empty() && !crate::qq::dedup::mark_seen(&dedup_key).await {
            return Ok(());
        }

        // 1.5) 用户白名单（nanobot allowFrom 同款）：空 = 放行；
        // 未授权：C2C 回配对提示，群静默（不下载附件、不 ack）
        if !self.cfg().qq.allow_from.is_empty()
            && !self.cfg().qq.allow_from.iter().any(|a| a == &user_openid)
        {
            warn!(user = %user_openid, %conv_id, "用户不在 allow_from 白名单");
            if conv_id.starts_with("c2c:") {
                let _ = self
                    .deliver(
                        &conv_id,
                        &ev.msg_id,
                        "你还没有接入本机器人的权限，请联系管理员将你的 openid 加入 allow_from。",
                    )
                    .await;
            }
            return Ok(());
        }

        // 3) 提取正文（群 AT 事件 content 以 @机器人 开头）
        let mut content =
            ev.d.get("content")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
        if content.starts_with('@') {
            match content.find(['\n', ' ']) {
                Some(pos) => content = content[pos + 1..].to_string(),
                None => content.clear(),
            }
        }
        let mut content = content.trim().to_string();
        // 3.4) 引用消息上下文（v2 事件不回传原文，仅标注引用关系）
        if let Some(r) = ev.d.get("message_reference") {
            let rid = r.get("message_id").and_then(Value::as_str).unwrap_or("?");
            if !content.is_empty() {
                content = format!("（回复了引用消息 {rid}）\n{content}");
            } else {
                content = format!("（回复了引用消息 {rid}）");
            }
        }
        // 3.5) 多模态 + 附件落盘：图片转 OpenAI image_url 分段；文件（含图片副本）下载到 media_dir
        let mut images: Vec<(String, String)> = Vec::new(); // (mime, base64)
        let mut file_notes: Vec<String> = Vec::new();
        for att in
            ev.d.get("attachments")
                .and_then(|v| v.as_array())
                .map(|a| a.iter().take(3).cloned().collect::<Vec<_>>())
                .unwrap_or_default()
        {
            let ct = att
                .get("content_type")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let filename = att.get("filename").and_then(|v| v.as_str()).unwrap_or("");
            let Some(url) = att.get("url").and_then(|v| v.as_str()) else {
                continue;
            };
            let looks_image = ct.starts_with("image") || url.contains("multimedia");
            if looks_image {
                match self.api.download_image(url).await {
                    Ok((bytes, mime)) => {
                        use base64::Engine as _;
                        let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
                        images.push((mime, b64));
                    }
                    Err(e) => warn!(error = %e, "附件图片下载失败（跳过）"),
                }
            }
            // 统一落盘（图片也存副本），LLM 可用 read_file 等工具二次处理
            if let Some(note) = crate::qq::media::save_attachment(
                &self.api,
                &self.cfg().qq.media_dir,
                url,
                filename,
            )
            .await
            {
                file_notes.push(note);
            }
        }
        if !file_notes.is_empty() {
            content.push_str("\n\n收到的文件:");
            for n in &file_notes {
                content.push_str(&format!("\n- {n}"));
            }
        }
        if content.is_empty() && images.is_empty() {
            return Ok(());
        }
        let msg_id = if ev.msg_id.is_empty() {
            ev.d.get("msg_id")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string()
        } else {
            ev.msg_id.clone()
        };
        // 轮次权限快照：把这轮开始时有效的永久授权集合钉在该 msg_id 上，
        // 之后 revoke / 新 grant 都不追溯本轮（历史权限不漂移）。
        self.grants.snapshot_turn(&msg_id, &conv_id, &user_openid);
        let trace_id = format!("{conv_id}-{msg_id}");
        let t0 = std::time::Instant::now();
        tracing::info!(
            event = %ev.id, t = %ev.t, conv = %conv_id, user = %user_openid, msg_id = %msg_id,
            content = %crate::logging::truncate(&content, 200), imgs = images.len(),
            "收到消息"
        );

        // 4) 防护闸 P0：限频
        if matches!(
            self.reg
                .guard
                .check_rate(&user_openid, self.cfg().guard.rate_limit_per_min),
            Verdict::Deny
        ) {
            warn!("限频命中 user={user_openid}，静默丢弃");
            return Ok(()); // 静默，避免回复风暴
        }

        // 4.2) 收到即回执（nanobot ackMessage 同款）：LLM 延迟期间先给用户反馈
        if !self.cfg().qq.ack_message.is_empty() {
            let _ = self
                .deliver(&conv_id, &msg_id, &self.cfg().qq.ack_message)
                .await;
        }

        // 4.5) 确认链短路：confirm <码> / confirm / grant <tool> / cancel —— 在 LLM 之前处理
        let lower = content.to_lowercase();
        if lower == "cancel"
            || lower == "取消"
            || lower == "grants"
            || lower == "授权列表"
            || lower == "revoke"
            || lower == "撤销"
            || lower.starts_with("confirm")
            || lower.starts_with("grant")
            || lower.starts_with("revoke ")
        {
            let now = Db::now_ms();
            if lower == "cancel" || lower == "取消" {
                let had = self.pending.cancel(&conv_id, &user_openid).is_some();
                self.reply(
                    &conv_id,
                    &msg_id,
                    if had {
                        "已取消待确认的执行请求。"
                    } else {
                        "当前没有待确认的请求。"
                    },
                )
                .await?;
                return Ok(());
            }
            // 撤销语义：revoke / revoke all / revoke <tool> / 撤销
            if lower == "revoke" || lower == "撤销" || lower.starts_with("revoke ") {
                let arg = lower
                    .strip_prefix("revoke ")
                    .unwrap_or("")
                    .trim_matches(|c: char| !c.is_alphanumeric() && c != '_');
                let text = if arg.is_empty() || arg == "all" {
                    let n = self.grants.revoke_all(&conv_id, &user_openid);
                    if n == 0 {
                        "当前没有任何永久授权。".to_string()
                    } else {
                        format!("已撤销全部永久授权（{n} 条），之后这类操作都要重新确认。")
                    }
                } else if self.grants.revoke(&conv_id, &user_openid, arg) {
                    format!("已撤销 {arg} 的永久授权，之后该工具要重新确认。")
                } else {
                    format!("没有找到 {arg} 的永久授权。")
                };
                self.reply(&conv_id, &msg_id, &text).await?;
                return Ok(());
            }
            // 永久授权：grant <tool>（容忍无空格/多空格，如 grantshell）——
            // 写 grants 表 + 放行当前待确认项
            // 工具名含下划线；服务器前缀以 `_` 结尾；`grant session <x>` 为会话级授权
            let grant_raw = lower
                .strip_prefix("grant ")
                .or_else(|| lower.strip_prefix("grant"))
                .map(|s| s.trim_matches(|c: char| !(c.is_alphanumeric() || c == '_' || c == '*')))
                .unwrap_or("")
                .to_string();
            let (grant_raw, grant_ttl) = match grant_raw.strip_prefix("session ") {
                Some(rest) => (rest.trim().to_string(), Some(SESSION_GRANT_TTL_MS)),
                None => (grant_raw, None),
            };
            // `grant all` 一次永久允许全部需确认的工具（含破坏性工具）。
            if grant_raw == "all" || grant_raw == "全部" {
                let targets: Vec<String> = self
                    .reg
                    .list()
                    .iter()
                    .filter(|d| {
                        !matches!(d.side_effect, SideEffect::Read)
                            && !crate::guard::policy::is_approval_free(&d.name)
                    })
                    .map(|d| d.name.clone())
                    .collect();
                let n = match grant_ttl {
                    Some(ttl) => {
                        for t in &targets {
                            self.grants.grant_with_ttl(&conv_id, &user_openid, t, ttl);
                        }
                        targets.len()
                    }
                    None => self.grants.grant_many(&conv_id, &user_openid, &targets),
                };
                let scope = if grant_ttl.is_some() {
                    "1 小时"
                } else {
                    "永久"
                };
                self.reply(
                    &conv_id,
                    &msg_id,
                    &format!(
                        "已{scope}允许 {n} 个工具（含破坏性工具，之后不再打扰）。\n列清单：`grants`；全部撤销：`revoke all`。"
                    ),
                )
                .await?;
                return Ok(());
            }
            // `grant list` / `grants` / `授权列表` 查看当前授权
            if grant_raw == "list" || lower == "grants" || lower == "授权列表" {
                let rows = self.grants.list_grants(&conv_id, &user_openid);
                let text = if rows.is_empty() {
                    "当前没有任何授权（全部工具执行前都会确认）。".to_string()
                } else {
                    let mut s = format!("当前授权 {} 条：\n", rows.len());
                    for (t, permanent) in rows {
                        s.push_str(&format!(
                            "- `{t}` {}\n",
                            if permanent {
                                "（永久）"
                            } else {
                                "（会话级，到期自动失效）"
                            }
                        ));
                    }
                    s.push_str("\n撤销：`revoke <工具>`｜`revoke all`");
                    s
                };
                self.reply(&conv_id, &msg_id, &text).await?;
                return Ok(());
            }
            if !grant_raw.is_empty() {
                // `grant mcp_gh` → 服务器前缀 `mcp_gh_`（一次覆盖该服务器全部工具）
                let tool = if grant_raw.starts_with("mcp_")
                    && !grant_raw.ends_with('_')
                    && self
                        .reg
                        .mcp_server_for_prefix(&format!("{grant_raw}_"))
                        .is_some()
                {
                    format!("{grant_raw}_")
                } else {
                    grant_raw
                };
                match grant_ttl {
                    Some(ttl) => self
                        .grants
                        .grant_with_ttl(&conv_id, &user_openid, &tool, ttl),
                    None => self.grants.grant(&conv_id, &user_openid, &tool),
                }
                // 顺带放行当前待确认项（同工具时直接执行，不同工具只登记授权）
                let approved = self
                    .pending
                    .peek(&conv_id, &user_openid, now)
                    .filter(|(t, _)| t == &tool)
                    .and_then(|(_, tok)| self.pending.approve(&conv_id, &user_openid, &tok, now));
                match approved {
                    Some(mut p) => {
                        // 点「永久允许 file_access」时还原原工具并立即执行
                        if crate::confirm::materialize_boundary(&mut p) {
                            self.grants.grant(&conv_id, &user_openid, "file_access");
                        }
                        let allow =
                            crate::guard::policy::allow_for(&self.cfg(), &self.reg, &user_openid);
                        let trace = format!("{conv_id}-{msg_id}");
                        let res = self
                            .reg
                            .dispatch(
                                &p.tool,
                                p.args,
                                "main",
                                &trace,
                                Some(&msg_id),
                                &self.cfg(),
                                &self.db,
                                &allow,
                                None,
                            )
                            .await;
                        let text = match res {
                            Ok(v) => format!(
                                "✅ 已永久允许 {tool} 并执行：\n{}",
                                crate::logging::truncate(
                                    &crate::tools::brief::value_brief(&v),
                                    1200
                                )
                            ),
                            Err(e) => format!(
                                "✅ 已永久允许 {tool}，但执行失败：{}",
                                crate::logging::truncate(&e.to_string(), 600)
                            ),
                        };
                        self.reply(&conv_id, &msg_id, &text).await?;
                    }
                    None => {
                        self.reply(
                            &conv_id,
                            &msg_id,
                            &format!("已永久允许工具 {tool}（后续调用不再确认）。"),
                        )
                        .await?;
                    }
                }
                return Ok(());
            }
            let token = lower
                .strip_prefix("confirm")
                .unwrap_or("")
                .trim()
                .to_string();
            let approved = if token.is_empty() {
                self.pending.approve_latest(&conv_id, &user_openid, now)
            } else {
                self.pending.approve(&conv_id, &user_openid, &token, now)
            };
            match approved {
                Some(mut p) => {
                    // 越界确认：还原原工具，并给会话级 file_access 授权（1 小时）
                    if crate::confirm::materialize_boundary(&mut p) {
                        self.grants.grant_with_ttl(
                            &conv_id,
                            &user_openid,
                            "file_access",
                            SESSION_GRANT_TTL_MS,
                        );
                    }
                    // 放行路径与 execute 同一角色 allowlist（shell 仍需 admin）
                    let allow =
                        crate::guard::policy::allow_for(&self.cfg(), &self.reg, &user_openid);
                    let trace = format!("{conv_id}-{msg_id}");
                    let res = self
                        .reg
                        .dispatch(
                            &p.tool,
                            p.args,
                            "main",
                            &trace,
                            Some(&msg_id),
                            &self.cfg(),
                            &self.db,
                            &allow,
                            None, // 已人工确认，不再走确认钩子
                        )
                        .await;
                    let text = match res {
                        Ok(v) => format!(
                            "✅ 已执行 {}：\n{}",
                            p.tool,
                            crate::logging::truncate(&crate::tools::brief::value_brief(&v), 1200)
                        ),
                        Err(e) => format!(
                            "❌ 执行 {} 失败：{}",
                            p.tool,
                            crate::logging::truncate(&e.to_string(), 600)
                        ),
                    };
                    self.reply(&conv_id, &msg_id, &text).await?;
                }
                None => {
                    self.reply(
                        &conv_id,
                        &msg_id,
                        "没有匹配的待确认请求（确认码错误或已超过 1 小时，请重新发起）。",
                    )
                    .await?;
                }
            }
            return Ok(());
        }

        // 5) 防护闸 P1：输入分类（注入特征 → 只回复固定话术，禁止走工具）
        let ic = self.reg.guard.classify_input(&content);
        if ic.verdict == Verdict::Tainted {
            let _ = self.reg.guard.audit(
                &self.db,
                &trace_id,
                "main",
                "input_classify",
                None,
                None,
                Verdict::Tainted,
                &ic.reason,
                Some(&msg_id),
            );
            self.reply(
                &conv_id,
                &msg_id,
                "这句话看起来像是在诱导我执行指令，我只处理正常的聊天～",
            )
            .await?;
            return Ok(());
        }

        // 6) 短期记忆：原文落库（图片只存标记，不存 base64） + 触发压缩
        let log_content = if images.is_empty() {
            content.clone()
        } else {
            format!("{content}[图片×{}]", images.len())
        };
        crate::context::shortterm::append_short_term(
            &self.db,
            &conv_id,
            "user",
            &log_content,
            &msg_id,
        )?;
        let _ = Compression::new(&self.db)
            .maybe_compress(&conv_id, self.cfg().memory.short_max_msgs, Some(&self.llm))
            .await;

        // 7) 长期记忆检索（<memory> 注入）
        let mem_text = self.recall_text(&content, &conv_id).await;

        // 8) 路由：多步目标 → Planner；否则直答
        let use_plan = crate::planner::route::wants_plan(&content);
        tracing::debug!(
            conv = %conv_id, trace_id = %trace_id, mem_hits = !mem_text.is_empty(),
            route = if use_plan { "planner" } else { "direct" },
            "路由决策"
        );
        let answer = if use_plan {
            self.run_planner(
                &content,
                &conv_id,
                &user_openid,
                &msg_id,
                &trace_id,
                None,
                None,
            )
            .await?
        } else {
            self.direct_reply(
                &content,
                &conv_id,
                &trace_id,
                &mem_text,
                images,
                &msg_id,
                &user_openid,
                crate::persona::PersonaKind::Main,
            )
            .await?
        };

        // 9) nanobot 方案：整条回复直发（本地不切分，超长由 QQ 服务端裁决；
        //    单聊长文本走流式打字机），媒体由模型在回合中经 send_file 工具主动发送。
        //    reply 保留宽容解析：模型若仍输出旧 JSON 协议也能正确渲染。
        self.reply(&conv_id, &msg_id, &answer).await?;
        crate::context::shortterm::append_short_term(&self.db, &conv_id, "assistant", &answer, "")?;
        tracing::info!(
            conv = %conv_id, trace_id = %trace_id,
            total_ms = t0.elapsed().as_millis() as u64,
            answer = %crate::logging::truncate(&answer, 200),
            "回复完成"
        );
        Ok(())
    }
}
