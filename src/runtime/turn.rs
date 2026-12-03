//! 对话回合：直答（含工具循环与预算收尾）与 planner 编排。
use super::*;

impl Runtime {
    #[allow(clippy::too_many_arguments)]
    pub async fn direct_reply(
        &self,
        content: &str,
        conv_id: &str,
        trace_id: &str,
        mem_text: &str,
        images: Vec<(String, String)>,
        msg_id: &str,
        user_openid: &str,
        persona_kind: crate::persona::PersonaKind,
    ) -> AppResult<String> {
        let window = Compression::new(&self.db)
            .window_segment(conv_id, WINDOW_TOKEN_BUDGET)
            .unwrap_or_default();
        let window_text = window.join("\n");
        let kind =
            if content.chars().count() <= 12 && !content.contains('？') && !content.contains('?') {
                RouteKind::Chitchat
            } else {
                RouteKind::Qa
            };
        // system prompt：稳定指令（身份/规则/回复协议/工具观/技能清单），不含用户问题——
        // 问题走独立 user 消息，便于缓存与多轮复用。
        // 技能走 nanobot 同款渐进式加载：always 全文常驻 + 其余列摘要由模型自主 read_file。
        let skill_set = self.skill_set();
        let skill_sections = skill_set.system_sections();
        // 硬规则（身份/回复协议/工具观/技能清单）在 base，人格只能追加。
        // 当前时间随轮注入（time_now 工具之外的兜底）：报告/巡检类输出不再靠模型猜年份。
        let now_line = chrono::Local::now().format("%Y-%m-%d %H:%M（%A，本地时区）");
        let base = format!(
            "你是 minibot，一个跑在 QQ 上的助手。回答简洁、口语化、直接给结论；\
             <memory> 与 <recent> 是内部上下文，不要复述标签本身。\
             当前时间：{now_line}（以它为准，不要自行推算日期）。\
             {REPLY_PROTOCOL}\n\
             已提供若干工具（function calling）：需要查时间/读文件/执行命令/搜索网页等实际操作时，\
             先调用工具拿到结果，最终回复仍按上面的纯文本规则输出。{}",
            if skill_sections.is_empty() {
                String::new()
            } else {
                format!("\n\n{skill_sections}")
            }
        );
        let persona = crate::persona::load(&crate::service::home());
        tracing::debug!(
            soul_chars = persona.soul.chars().count(),
            user_chars = persona.user.chars().count(),
            worker = persona_kind == crate::persona::PersonaKind::Worker,
            "人格已装配"
        );
        let mut sys_prompt = crate::persona::render_system(&base, &persona, persona_kind);
        // 显式调用：用户写 `$skill-name` → 当轮把该技能全文注入（always 技能已常驻，跳过重复）
        {
            let names = crate::skills::explicit_names(content, &skill_set);
            if let Some(block) = crate::skills::explicit_block(&skill_set, &names, true) {
                tracing::debug!(skills = ?names, "显式调用的技能已注入本轮");
                sys_prompt.push_str("\n\n");
                sys_prompt.push_str(&block);
            }
        }
        // 用户消息：问题 + 注入的上下文（多模态时图片挂在同一条 user 消息上）
        let user_text = format!(
            "<memory>\n{mem_text}\n</memory>\n\n\
             <recent>\n{window_text}\n</recent>\n\n\
             用户消息：{content}"
        );
        let first_user = if images.is_empty() {
            json!({"role": "user", "content": user_text})
        } else {
            let mut parts = vec![json!({"type": "text", "text": user_text})];
            for (mime, b64) in images {
                parts.push(json!({
                    "type": "image_url",
                    "image_url": {"url": format!("data:{mime};base64,{b64}") }
                }));
            }
            json!({"role": "user", "content": parts})
        };
        // 工具循环：按调用者角色过滤工具集，全链路走 registry（guard/审计/确认/熔断）
        // allow_for 语义与 dispatch 一致：admin 返回空=不过限（全集）；非 admin=全集减管理工具。
        let from_allow_for = crate::guard::policy::allow_for(&self.cfg(), &self.reg, user_openid);
        let allow: std::collections::HashSet<String> = if from_allow_for.is_empty() {
            self.reg
                .list()
                .into_iter()
                .map(|d| d.name.clone())
                .collect()
        } else {
            from_allow_for.into_iter().collect()
        };
        let tools: Vec<serde_json::Value> = self
            .reg
            .list()
            .into_iter()
            .filter(|d| allow.contains(d.name.as_str()))
            .map(|d| d.to_llm_function())
            .collect();
        let exec = RuntimeExecutor {
            reg: self.reg.clone(),
            db: self.db.clone(),
            cfg: self.cfg.get(),
            pending: self.pending.clone(),
            grants: self.grants.clone(),
            confirm_sender: self.confirm_sender.clone(),
            allow_override: None,
        };
        let ctx = ToolCtx {
            session_id: conv_id.to_string(),
            msg_id: msg_id.to_string(),
            user_openid: user_openid.to_string(),
            conversation_id: conv_id.to_string(),
        };
        let mut msgs = vec![json!({"role": "system", "content": sys_prompt}), first_user];
        // nanobot 方案（agent/runner.py:710-734）：finish_reason=length（输出截断）
        // 时不丢内容——已产出片段入 parts，追加续写提示让模型从已投递尾部之后无缝
        // 继续，最多 3 次；最终拼接返回。
        let mut parts: Vec<String> = Vec::new();
        let mut recoveries = 0u32;
        const MAX_LENGTH_RECOVERIES: u32 = 3;
        const LENGTH_RECOVERY_TAIL_CHARS: usize = 400;
        // 预算来自配置（agent.max_direct_tool_rounds，默认 200），clamp 兜住手改配置的越界值。
        let rounds = self.cfg().agent.max_direct_tool_rounds.clamp(1, 1000);
        // 提示词字符预算（估算）：长工具链会把请求撑过上游上下文窗口 → 400。
        // 超限时成组丢弃最旧的「assistant(tool_calls)+tool 结果」，保住配对合法。
        let prompt_budget_chars = self.cfg().llm.max_prompt_chars.max(10_000);
        for round in 0..rounds {
            let out = self
                .llm
                .complete_with_tools(kind, &msgs, &tools, conv_id, trace_id, &self.db)
                .await?;
            if out.tool_calls.is_empty()
                && out.finish_reason == "length"
                && recoveries < MAX_LENGTH_RECOVERIES
            {
                recoveries += 1;
                let tail: String = {
                    let chars: Vec<char> = out.content.chars().collect();
                    let start = chars.len().saturating_sub(LENGTH_RECOVERY_TAIL_CHARS);
                    chars[start..].iter().collect()
                };
                tracing::info!(conv = %conv_id, trace_id, round, recoveries, "输出截断，触发续写恢复");
                parts.push(out.content.clone());
                msgs.push(json!({"role": "assistant", "content": out.content}));
                msgs.push(json!({
                    "role": "user",
                    "content": format!(
                        "你的上一条回复因达到输出长度上限被截断。以下尾部已投递给用户，视为不可变上下文，不要再输出：\n<already_delivered_tail>\n{tail}\n</already_delivered_tail>\n请从该尾部之后紧接的内容开始继续输出，不要重复已投递文本，也不要输出任何解释。"
                    )
                }));
                continue;
            }
            if out.tool_calls.is_empty() {
                let mut final_text = parts.join("");
                final_text.push_str(&out.content);
                return Ok(final_text);
            }
            // assistant 轮：原样回传（content 可能为 null）+ tool_calls
            let raw_calls: Vec<serde_json::Value> = out
                .tool_calls
                .iter()
                .map(|c| {
                    json!({"id": c.id, "type": "function",
                           "function": {"name": c.name, "arguments": c.arguments}})
                })
                .collect();
            let assistant_content = if out.content.trim().is_empty() {
                serde_json::Value::Null
            } else {
                json!(out.content)
            };
            msgs.push(json!({
                "role": "assistant",
                "content": assistant_content,
                "tool_calls": raw_calls
            }));
            for tc in &out.tool_calls {
                tracing::debug!(
                    conv = %conv_id, trace_id, round, tool = %tc.name,
                    "直答工具调用"
                );
                let res = exec.execute(&tc.name, &tc.arguments, &ctx).await;
                let text = match res {
                    Ok(v) => v,
                    Err(e) => format!("工具执行失败: {e}"),
                };
                msgs.push(json!({
                    "role": "tool",
                    "tool_call_id": tc.id,
                    "content": crate::logging::truncate(&text, 4000)
                }));
            }
            crate::llm::history::trim_tool_history(&mut msgs, prompt_budget_chars);
        }
        // 预算耗尽：不是硬失败，而是转入一次「无工具收尾」请求
        // （nanobot agent/runner.py:1336 _try_finalize_after_max_iterations 同款语义）。
        tracing::warn!(conv = %conv_id, trace_id, rounds, "直答工具预算耗尽，转入无工具收尾");
        let mut final_msgs = msgs.clone();
        final_msgs.push(json!({"role": "user", "content": BUDGET_EXHAUSTED_FINALIZE_PROMPT}));
        let mut text = parts.join("");
        let fin = self
            .llm
            .complete_with_tools(kind, &final_msgs, &[], conv_id, trace_id, &self.db)
            .await;
        match fin {
            Ok(o) if o.tool_calls.is_empty() && !o.content.trim().is_empty() => {
                text.push_str(&o.content);
                tracing::info!(conv = %conv_id, trace_id, rounds, "收尾成功，任务以答复结束");
                Ok(text)
            }
            other => {
                let why = match &other {
                    Ok(o) => format!(
                        "收尾答复无效（tool_calls={}, len={}）",
                        o.tool_calls.len(),
                        o.content.len()
                    ),
                    Err(e) => format!("收尾请求失败：{e}"),
                };
                tracing::warn!(conv = %conv_id, trace_id, rounds, "{why}");
                if !text.trim().is_empty() {
                    text.push_str("\n\n");
                }
                text.push_str(&format!(
                    "（已达到本轮工具调用上限 {rounds} 次，任务可能尚未完成，建议拆成更小的步骤再试。）"
                ));
                Ok(text)
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn run_planner(
        &self,
        goal: &str,
        conv_id: &str,
        user_openid: &str,
        msg_id: &str,
        trace_id: &str,
        allow_override: Option<Vec<String>>,
        role: Option<String>,
    ) -> AppResult<String> {
        let exec = Arc::new(RuntimeExecutor {
            reg: self.reg.clone(),
            db: self.db.clone(),
            cfg: self.cfg.get(),
            pending: self.pending.clone(),
            grants: self.grants.clone(),
            confirm_sender: self.confirm_sender.clone(),
            allow_override,
        });
        let llm = Arc::new(RuntimeLlm {
            llm: self.llm.clone(),
            db: self.db.clone(),
            conv_id: conv_id.to_string(),
            trace_id: trace_id.to_string(),
        });
        let experiences = MemoryStore::new(&self.db)
            .top_experiences(2)
            .unwrap_or_default()
            .into_iter()
            .map(|(task, lesson)| format!("{task}: {lesson}"))
            .collect::<Vec<_>>();
        let ctx = ToolCtx {
            session_id: conv_id.to_string(),
            msg_id: msg_id.to_string(),
            user_openid: user_openid.to_string(),
            conversation_id: conv_id.to_string(),
        };
        let mut planner = Planner::new(exec, llm, ctx, experiences);
        planner.set_max_parallel(self.cfg().agent.max_parallel_nodes);
        // 技能段（nanobot 渐进式加载，无关键词匹配）：随任务目标注入，
        // 规划器与节点内的 LLM 均可按摘要 read_file 读取技能全文。
        let skill_ctx = self.skill_set().system_sections();
        let now_line = chrono::Local::now().format("%Y-%m-%d %H:%M（本地时区）");
        let mut goal_owned = if skill_ctx.is_empty() {
            goal.to_string()
        } else {
            format!("{skill_ctx}\n\n【任务目标】\n{goal}")
        };
        // 规划路径同样带当前时间（报告/巡检输出不猜年份）
        goal_owned = format!("【当前时间】{now_line}\n\n{goal_owned}");
        // 角色人格（P3）：命名人格 > persona/worker.md > SOUL；只影响语气与做法。
        if let Some(role) = role.filter(|r| !r.is_empty()) {
            goal_owned = format!("【角色设定】\n{role}\n\n{goal_owned}");
        }
        let (answer, reason) = planner.run(&goal_owned).await?;

        // 自进化：任务后单次反思产物落 experiences（可审计）
        let (success, score) = match reason {
            TerminationReason::RootDone => (true, 0.8),
            _ => (false, 0.2),
        };
        let _ = MemoryStore::new(&self.db).add_experience(
            "qq_task",
            &format!("{reason:?}"),
            "",
            success,
            score,
        );

        let mut out = answer;
        if reason != TerminationReason::RootDone {
            out.push_str(&format!("\n（任务未完全达成：{reason:?}）"));
        }
        Ok(out)
    }
}
