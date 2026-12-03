//! 出站与交互：文本/媒体发送、按钮交互、中断提示、记忆召回。
use super::*;

impl Runtime {
    pub(super) async fn recall_text(&self, query: &str, conv_id: &str) -> String {
        let Ok(emb) = self.embedder.embed(query).await else {
            return String::new();
        };
        match MemoryStore::new(&self.db).recall(query, &emb, conv_id) {
            Ok(hits) if !hits.is_empty() => hits
                .iter()
                .map(|h| format!("- [{}·{:.2}] {}", h.kind, h.score, h.content))
                .collect::<Vec<_>>()
                .join("\n"),
            _ => String::new(),
        }
    }

    /// 入站附件落盘（nanobot media_dir 同款）：SSRF 校验 + 文件名净化 + 扩展名嗅探。
    /// 互动事件：PUT /interactions/{id} 回应（type=11 按钮回调 / 12 快捷菜单必须回应，
    /// 否则客户端一直 loading；同一 interaction_id 只能回应一次）。
    /// 按钮回调数据（resolved.button_data）作为一条用户消息进入既有文本流水线——
    /// 点击按钮 = 发一条文本，与文本交互共用限频/确认链/记忆/技能/规划全链路。
    pub(super) async fn handle_interaction(&self, ev: &QqEvent) -> AppResult<()> {
        let d = &ev.d;
        let iid = d
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let itype = d.get("type").and_then(Value::as_i64).unwrap_or(0);
        let scene = d.get("scene").and_then(Value::as_str).unwrap_or("");
        let (conv_id, user_openid) = if scene == "group" {
            let gid = d.get("group_openid").and_then(Value::as_str).unwrap_or("");
            let member = d
                .get("group_member_openid")
                .and_then(Value::as_str)
                .unwrap_or("");
            (format!("group:{gid}"), member.to_string())
        } else {
            let uid = d.get("user_openid").and_then(Value::as_str).unwrap_or("");
            (format!("c2c:{uid}"), uid.to_string())
        };
        let button_data = d
            .pointer("/data/resolved/button_data")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        tracing::info!(
            interaction = %iid, itype, conv = %conv_id, user = %user_openid,
            data = %crate::logging::truncate(&button_data, 100),
            "互动事件"
        );
        if !iid.is_empty()
            && let Err(e) = self.api.respond_interaction(&iid, 0).await
        {
            warn!("互动回应失败（{e}）");
        }
        if matches!(itype, 11 | 12) && !button_data.is_empty() {
            let mut vd = json!({"content": button_data, "author": {"id": user_openid}});
            if scene == "group" {
                vd["group_openid"] =
                    Value::String(conv_id.trim_start_matches("group:").to_string());
            } else {
                vd["user_openid"] = Value::String(user_openid.clone());
            }
            let vev = QqEvent {
                t: if scene == "group" {
                    "GROUP_AT_MESSAGE_CREATE"
                } else {
                    "C2C_MESSAGE_CREATE"
                }
                .into(),
                d: vd,
                id: format!("BTN:{iid}"),
                msg_id: String::new(),
            };
            return self.handle_event_inner(&vev).await;
        }
        Ok(())
    }

    /// 发送回复：先解析富回复标记（markdown/文件/链接媒体/按钮），纯文本走
    /// group:/c2c: 前缀路由；带 msg_id+msg_seq 走被动窗口（群 60min/单聊 5min），失败重试一次。
    /// 单聊长文本（>600 字符）优先走流式打字机（/stream_messages），失败回退普通分段发送。
    /// 发送回复（nanobot 同款协议）：LLM 输出 JSON {"text":..., "media":["路径|链接",...]}。
    /// 媒体先发（msg_type=7 富媒体），文本后发；非 JSON 输出整体按纯文本兜底。
    pub(super) async fn reply(&self, conv_id: &str, msg_id: &str, seg: &str) -> AppResult<()> {
        let (text, media) = crate::llm::reply::parse_reply_json(seg);
        for src in &media {
            if let Err(e) = crate::qq::media::send_media(&self.api, conv_id, msg_id, src).await {
                warn!("媒体发送失败({src}): {e}");
                self.send_text(conv_id, msg_id, &format!("（附件发送失败：{e}）"))
                    .await?;
            }
        }
        if !text.is_empty() {
            self.send_text(conv_id, msg_id, &text).await?;
        }
        Ok(())
    }

    /// 启动自愈：上一次进程是被强杀/断电带走的，用户消息已经落库但没有助手回复。
    /// 对这类「半截对话」发一条回执，避免用户以为被无视；随后落一条 assistant 记录，
    /// 保证同一条消息不会在每次重启时重复打扰。最多处理 3 个会话。
    pub async fn notify_interrupted(self: Arc<Self>) {
        let cutoff = Db::now_ms() - 24 * 3600 * 1000;
        let rows = match crate::store::recovery::unanswered_user_messages(&self.db, cutoff, 3) {
            Ok(v) => v,
            Err(e) => {
                warn!("中断回执查询失败: {e}");
                return;
            }
        };
        for (conv_id, content) in rows {
            if !(conv_id.starts_with("c2c:") || conv_id.starts_with("group:")) {
                continue;
            }
            let preview: String = content.chars().take(40).collect();
            let text = format!(
                "⚠️ 上次处理被中断（进程异常退出/断电），这条消息没跑完：{preview}\n需要重新处理就把它再发一遍。"
            );
            match self.send_text(&conv_id, "", &text).await {
                Ok(_) => info!(conv = %conv_id, "已发送中断回执"),
                Err(e) => warn!("中断回执发送失败({conv_id}): {e}"),
            }
            let _ = crate::context::shortterm::append_short_term(
                &self.db,
                &conv_id,
                "assistant",
                "（系统：上次处理被中断，已提示用户重发）",
                "",
            );
        }
    }

    /// 统一投递：所有「非按钮」出站消息都走这里，保证 `[qq] msg_format`
    /// 对对话回复、附件提示、中断回执、cron 结果、heartbeat 通知一视同仁。
    /// `msg_id` 传空 = 主动消息（不走被动窗口，受平台频控）。
    pub(crate) async fn deliver(&self, conv_id: &str, msg_id: &str, text: &str) -> AppResult<()> {
        self.send_text(conv_id, msg_id, text).await
    }

    /// 纯文本发送：单聊长文本流式优先（带按钮时跳过流式），失败回退分段重试。
    /// 出站前清洗模型泄漏的 `<tool_call>` 文本标记（两种实测形态见 sanitize_tool_markup）。
    pub(super) async fn send_text(&self, conv_id: &str, msg_id: &str, seg: &str) -> AppResult<()> {
        let seg = {
            let cleaned = crate::llm::reply::sanitize_tool_markup(seg);
            if cleaned != seg {
                tracing::warn!(conv = %conv_id, msg_id, "回复正文含泄漏的工具调用标记，已清洗出站");
            }
            cleaned
        };
        if seg.is_empty() {
            return Ok(());
        }
        if let Some(target) = conv_id.strip_prefix("c2c:")
            && !msg_id.is_empty()
            && seg.chars().count() > 600
        {
            match self.api.stream_c2c_text(target, msg_id, &seg).await {
                Ok(_) => {
                    tracing::debug!(chars = seg.chars().count(), "单聊流式发送完成");
                    return Ok(());
                }
                Err(e) => warn!("流式发送失败（{e}），回退普通发送"),
            }
        }
        for attempt in 0..2 {
            let use_md = crate::qq::send::markdown_enabled(&self.cfg());
            match crate::qq::send::send_once(&self.api, conv_id, msg_id, &seg, use_md).await {
                Ok(_) => return Ok(()),
                Err(e) if attempt == 0 => {
                    warn!("发送失败（{e}），500ms 后重试一次");
                    tokio::time::sleep(Duration::from_millis(500)).await;
                }
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }
}
