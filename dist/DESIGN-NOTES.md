# minibot 设计定案（专家团综合，lead 记录）

权威设计输入：专家团 6 份报告（task-1 架构 / task-3 记忆 / task-4 规划 / task-6 模型 / task-7 多智能体 / task-8 防护评测）。
待收：task-2（工具与 MCP）、task-5（知识库）。本文件是唯一合成的设计事实源。

## QQ 官方 API v2 事实（已核实）
- token: POST https://api.bot.qq.com/app/getAppAccessToken {appId, clientSecret} → {access_token, expires_in≈7200}；距过期 60s 内获取发新 token；业务错误在 body.code（100001/100007/100016/10004），HTTP 恒 200。头 `Authorization: QQBot {token}`。
- WS: GET {base}/gateway → wss；op10 Hello{heartbeat_interval} → op2 Identify{token, intents, shard:[0,1]} → op0 READY{session_id}；心跳 op1{d=最新s}→op11；断线 op6 Resume{token, session_id, seq}→补发→RESUMED；op7 要求重连；op9 会话作废。
- intents: 群/单聊=1<<25（GROUP_AT_MESSAGE_CREATE/C2C_MESSAGE_CREATE/FRIEND_ADD/GROUP_ADD_ROBOT…）；私信=1<<12；公域频道=1<<30。
- markdown 与按钮（2025-11 官方 FAQ 校对，bot_FAQ/index.md:107）：**单聊/群聊自定义 Markdown 消息、消息按钮已开放给所有机器人，无需申请 Markdown 模板**；keyboard 按钮只能挂 markdown 消息（msg-btn.md:9，msg_type=0 纯文本上会被平台静默忽略）；按钮结构 Button{render_data{label,style},action{type 0跳转/1回调/2指令,permission,data},unsupport_tips}，回调走 INTERACTION_CREATE→PUT /interactions/{id}。
- 发送: 群 POST /v2/groups/{group_openid}/messages；单聊 POST /v2/users/{user_openid}/messages；body{msg_type 0文本/2md/7富媒体/8卡片, content, msg_id, msg_seq, media}。
  被动回复（官方 docs/qq-bot-docs/develop/api-v2/autogen/api/v2_groups_group_openid_messages.post.md，2025-11 校对）：
  群聊 msg_id **60 分钟有效、每条消息 ≤5 次回复**（机器人管理员群 50 次）；单聊 C2C msg_id 5 分钟有效；
  群 msg_id 也可私聊回复发送者（需好友关系，共用同 msg_id 次数）；msg_seq 与 msg_id 联合去重。
  主动消息：**非"月 4 条"**——Bot 维度 60/qpm（认证）/30/qpm（未认证），单关系维度 20/qpm，每群每天最多接收 1000 条；接口频率 100 QPS。
  C2C 主动消息需用户在资料卡开启推送开关（C2C_MSG_RECEIVE/C2C_MSG_REJECT 事件）。旧 wiki 的"月 4 条"为频道机器人规则，已废弃，勿再引用。
- base: 生产 https://api.sgroup.qq.com；沙箱 https://sandbox.api.sgroup.qq.com。
- 扫码接入：q.qq.com 控制台扫码登录一键创建机器人 → AppID/AppSecret；minibot 做配置向导（打印控制台 URL+二维码引导+粘贴凭证写 config）。

## 已落地文件（事实层）
- Cargo.toml: tokio full, tokio-tungstenite 0.24(rustls), reqwest 0.12 json+rustls, rusqlite 0.32 bundled, serde, serde_json, toml 0.8, tracing(+env-filter), thiserror 2, futures-util；edition 2024。
- src/config.rs: Config{qq, llm, memory, agent, mcp, guard}，env 覆盖 MINIBOT_QQ_APPID/APPSECRET/LLM_API_BASE/LLM_API_KEY/LLM_MODEL；默认值全部内置（intents=1<<25, sandbox=true, heartbeat 45s, short_max 24, long_max 5000, half_life 168h, max_react 12, max_sub 4, evolve_every 5, rate 20/min）。
- src/qq/{mod,types,token,api,gateway}.rs：完整 token 管理器（缓存+invalidate）、QqApi（gateway_url/send_group/send_c2c/msg_seq/token_string()）、Gateway（Hello→Identify/Resume、心跳 select 循环、op7/9/11、READY、事件转发 QqEvent{t,d,id,msg_id}）。watch stop + 5s 重连。

## 成员设计定案
### task-1 架构（采纳）
- actor：WS→mpsc 总线(cap 256)→Dispatcher 按 ConvKey 路由 SessionActor；会话队列 cap 8 溢出回"处理中"；SessState {Idle,Planning,Acting,Observing,Replanning,Done,Failed}；Supervisor 退避重启（1s→60s cap+jitter，5次/分熔断）；DbActor 单写者 SQLite（WAL, busy_timeout 5s）；取消=ctrl channel 300ms 协作+abort() 兜底；启动序 config→db迁移→token预取→WS Identify；就绪前事件缓存 64；shell 工具须 on_cancel() + taskkill /T（Windows 子进程）。
### task-7 多智能体（采纳）
- 星型 Supervisor/Worker；AgentEnvelope{msg_id, conversation_id, trace_id, from, to, kind(EnveloKind::TaskAssign/TaskResult/TaskProgress/Interrupt/FinalAnswer/UserMessage/QqEvent), payload, ttl}；先落 agent_messages 表再投递。
- TaskRecord: revision CAS（UPDATE … WHERE revision=?），TaskStatus 9 态（Created/Dispatched/Running/WaitingSubtask/AwaitingReview/Completed/Failed/Cancelled/Orphaned）；lease TTL 30s 心跳 10s；reap_orphans 30s；中断级联 DFS 2s 未 ack→abort；子 Agent 间禁直连；stall=3 轮无进展；派发 payload{goal, context_refs, tool_allowlist, write_scope(glob), budget{max_turns,max_tokens,deadline_ms}}；结果{task_id, status, result_summary, artifacts[(path,sha256)], evidence, next_suggestions}；user_openid 角色映射 admin/member/guest（admin 才能触发 shell/子Agent）；进度 digest 节流 10s、每 msg_id ≤5 条。
### task-4 规划（采纳）
- Plan-and-Execute + ReAct 内循环 + 单次反思（Reflexion-lite）；PlanNode{id, goal, tool_hint, deps, validator, status, attempts, rollback_note}；MAX_PLAN_NODES=12，节点 MAX_STEPS=8（重跑×2），obs 截断 2000 chars；attempts≥2 触发局部重规划（脏区=失败节点+下游，已完成缓存复用）；终止 4 条：root Done / 预算 50k tok / 120s / 同(tool,args_hash)×3 循环 / 5 步无进展；TerminationReason 落库；plan JSON 解析失败重试 1 次后降级纯 ReAct；经验检索 top-2 注入；同失败模式 ≥3 次 → 归纳前置校验规则。
### task-6 模型（采纳）
- 三档 tier small/base/premium；路由 route(kind, elapsed, slo)：kind{Chitchat,Summarize→Small; Qa,ToolCall→Base; Plan→Premium}；SLO 首 token 3s（剩预算 < p50_ttft×1.5 降档）；成本 cap 0.5 USD/天/会话禁 premium；mark_bad 60s 冷却（首 token 超 8s/5xx/连续 2 次 JSON 解析失败）；恢复=3 次 summarize 探针；降级链 prefer→Base→Small；route_log/cost_ledger/shadow_log 落库；SSE 分段 1200 字符 2~3 段、同 msg_id msg_seq 递增、段间隔 ≥1s；usage 缺失用估算标 estimated；Ollama 本地 qwen2.5:3b 为降级档。
### task-3 记忆（采纳）
- 上下文 7 段预算 10k：system2k/tools1.5k/pinned0.5k/longmem1k/rag1k/window4k/working1k，超限从后往前裁。
- 短期窗 40 条或 0.75×预算 → 压缩：前半段 LLM 摘要 ≤300 tok 入摘要栈，原文先落 short_term_log。
- memories 表：id PK, scope, conv_id, user_id, kind(fact|pref|skill|event), content, summary, embedding BLOB(f32), keywords(bigram), importance, access_count, last_access_ts, created_ts, status(active|archived|forgotten), source_id, ts；FTS5 memories_fts + trigger。
- 检索分 = 0.45·cos + 0.25·BM25norm(bm25/(bm25+2)) + 0.15·importance + 0.10·freq + 0.05·recency(exp(-Δ/72h))；两路各 TOP_N=32 → RRF 1/(60+rank) → top8 注入（<memory> 标签+source_id）；访问计数异步回写。
- 遗忘分 = 0.4·recency + 0.3·freq_norm + 0.3·importance −（stale>30d? 0.1）；<0.25→archived；archived 30d→forgotten；容量 50k 按分升序淘汰；全部写 audit 可回滚（status 还原）。
- Embedder trait：HttpEmbedder(/embeddings) / HashEmbedder（fnv1a 256 维 L2 归一化，离线兜底）；维度不匹配触发后台重建；estimate_tokens=(chars+2)/3。
### task-8 防护（采纳）
- 流水线：classify_input→check_tool_call（白名单→schema→值域→预算四连）→sanitize_output（正则脱敏 token/手机号/身份证）；Verdict{Allow,Tainted,Deny,Escalate}；execute_wrapped 唯一工具入口（超时/取消/审计/重试集中）。
- 注入 6 点：P1 入口分类（"忽略之前/执行命令"→Tainted 禁转工具）；P2 <user_data> 标签；P3 RAG 带 source+不得触发写工具（<memory> 标签）；P4 工具参数二次校验+HTTP 域名白名单（禁 127.0.0.1/169.254.169.254/内网）；P5 每 N 轮 system 重申边界；P6 相似 prompt 计数复核。
- 熔断 CircuitBreaker：同工具 5 失败/10min→Open，300s 冷却→HalfOpen；LLM 失败率>50%/20→L2 降级；审计写失败→L3 停机；[USER_ID] 频率+权限；附件 MIME 白名单 ≤10MB/5s；循环检测 (tool,args_hash)×3→Deny。
- audit 表(id,ts,trace_id,agent_id,kind,tool,args_json,verdict,reason,msg_id)；trace_id={session}-{msg_id}-{seq}；guard.toml enabled=false 旁路。

## Open objectives
- 收 task-2（工具与 MCP）报告 → 融合后写完整实现（main.rs、runtime、planner、agents、tools、mcp）→ cargo check 通过 → 最终交付（含 README/占位符表/验证/回滚）。

### task-5 知识库（采纳，文件已落位并实测 5 passed）
- 全部落单 SQLite：FTS5 trigram 中文路 + BLOB 向量暴力余弦（护栏 20 万行）+ RRF 融合 score=0.6/(60+vec_rank)+0.4/(60+fts_rank)；不引 FAISS/sqlite-vec（>50 万块再迁，接口不变）。
- 嵌入：Embedder trait 双后端 HTTP（/embeddings，批次 32）+ FeatureHashEmbedder（确定性 3-shingle，dim=512）离线兜底；换后端按 embed_model 字段过滤旧向量。
- 文件：src/knowledge/{mod,chunk,embedder,index}.rs；docs/knowledge-engineering.md；回归夹具 .kb-verify/（cd .kb-verify && cargo test → 5 passed）。
- 切分：结构优先（#标题分节→超长滑窗 overlap 150→小节合并），max_chunk_chars=1200，parent_id="{source_id}#sec{n}"，fnv1a64 content_hash+simhash64 去重。
- 权限：SQL 层过滤 acl_scope+deleted_at；IM 附件带 conversation_id+expires_at，sweep_expired 软删；acl_promote 跨会话提升需接授权门+kb_ops 审计。
- 关键修复：chunk_id="{source_id}:v{index_version}:{seq}"（每版本独立行，修复旧版覆写导致 rollback=0）。
- FTS5 trigram 对 <3 字符查询返回空→走向量腿兜底。
