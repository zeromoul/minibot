//! LLM 客户端（task-6 定案）：
//! - 三档路由 kind → tier：Chitchat/Summarize→Small；Qa/ToolCall→Base；Plan→Premium
//! - SLO 首 token 3s；mark_bad 60s 冷却；成本 cap 0.5 USD/天/会话禁 premium
//! - 降级链 prefer→Base→Small；route_log/cost_ledger 落库；usage 缺失按 (chars+2)/3 估算标 estimated
//! - 回复分段：≤1200 字符切成 2~3 段，配合 msg_seq 递增（QQ 侧发送节流 ≥1s 由 session 层执行）
use crate::config::LlmCfg;
use crate::error::{AppError, AppResult};
use crate::llm::circuit::Circuit;
use crate::llm::provider::{self, ChannelRequest, Reasoning};
use crate::store::db::Db;
use reqwest::Client;
use rusqlite::params;
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RouteKind {
    Chitchat,
    Summarize,
    Qa,
    ToolCall,
    Plan,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tier {
    Small,
    Base,
    Premium,
}

impl Tier {
    fn model<'a>(&self, cfg: &'a LlmCfg) -> &'a str {
        match self {
            Tier::Small => &cfg.small_model,
            _ => &cfg.model,
        }
    }
    fn cost_per_mtok(&self) -> f64 {
        // 估算价（USD / 1M tokens，综合输入输出）；estimated 标记，真实价从 usage 上报校准
        match self {
            Tier::Small => 0.14,
            Tier::Base => 0.5,
            Tier::Premium => 2.0,
        }
    }
}

pub const SLO_FIRST_TOKEN_MS: u64 = 3000;
pub const BAD_COOLDOWN_MS: u64 = 60_000;
pub const DAILY_COST_CAP_USD: f64 = 0.5;
pub const SEGMENT_MAX_CHARS: usize = 1200;

#[derive(Debug)]
struct RouterState {
    bad_until: Option<Instant>,
    /// 首次连续失败时刻（预留观测输出，当前不消费）
    #[allow(dead_code)]
    bad_since: Option<Instant>,
}

pub struct LlmClient {
    http: Client,
    /// 协议适配器链：首个是主协议，其后是回退协议（`[llm].protocol_fallback`）
    providers: Vec<Box<dyn crate::llm::provider::Provider>>,
    /// 协议级熔断：同一「供应商+端点+协议」连续失败则短期跳过
    circuit: Arc<Circuit>,
    cfg: LlmCfg,
    /// 思考强度（解析自 `[llm].reasoning`）；`None` = 不干预，交给供应商默认
    reasoning: Option<Reasoning>,
    /// 小模型专用的思考强度（摘要 / 蒸馏 / 分类用它，留空则跟随 `reasoning`）
    reasoning_small: Option<Reasoning>,
    router: Mutex<RouterState>,
    cost_today_usd: AtomicU64, // f64 * 1e6 存整数
    day: Mutex<String>,
}

fn today() -> String {
    // UTC 日期字符串，用于每日成本账
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let days = secs / 86_400;
    format!("{days}")
}

#[derive(Debug, Deserialize)]
pub(crate) struct ChatResp {
    #[serde(default)]
    pub(crate) choices: Vec<Choice>,
    #[serde(default)]
    pub(crate) usage: Option<Usage>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct Choice {
    pub(crate) message: Message,
    #[serde(default)]
    pub(crate) finish_reason: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct Message {
    #[serde(default)]
    pub(crate) content: String,
    #[serde(default)]
    pub(crate) tool_calls: Option<Vec<RawToolCall>>,
    /// 推理模型的思考正文（DeepSeek-R1 / 星火 X 系 `reasoning_content`）。
    /// 空回复诊断用：thinking 烧满输出预算时 content 为空、这里非空、finish_reason=length。
    #[serde(default)]
    pub(crate) reasoning_content: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct RawToolCall {
    #[serde(default)]
    pub(crate) id: Option<String>,
    #[serde(default)]
    pub(crate) function: Option<RawFnCall>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct RawFnCall {
    pub(crate) name: String,
    #[serde(default)]
    pub(crate) arguments: String,
}

/// 直答工具循环的单个工具调用（OpenAI function-calling 形态）。
#[derive(Debug, Clone)]
pub struct ToolCallOut {
    pub id: String,
    pub name: String,
    pub arguments: String,
}

/// complete_with_tools 的返回：content 为空且 tool_calls 非空表示模型要调工具。
#[derive(Debug)]
pub struct LlmOut {
    pub content: String,
    pub tool_calls: Vec<ToolCallOut>,
    /// OpenAI finish_reason（stop/length/tool_calls/…），length=输出截断（续写恢复用）。
    pub finish_reason: String,
}

#[derive(Debug, Deserialize)]
pub(crate) struct Usage {
    pub(crate) prompt_tokens: u64,
    pub(crate) completion_tokens: u64,
}

/// 请求指纹：角色序列（连续同类压缩成 xN）+ 字符规模 + 图片/工具数量。
/// 只用于 HTTP 4xx 诊断，不含密钥正文；字符数是估算（序列化后长度）。
fn request_shape(req: &serde_json::Value) -> String {
    let msgs = req.get("messages").and_then(|m| m.as_array());
    let n = msgs.map(|a| a.len()).unwrap_or(0);
    let chars: usize = msgs
        .map(|a| a.iter().map(|m| m.to_string().len()).sum())
        .unwrap_or(0);
    let images = msgs
        .map(|a| {
            a.iter()
                .filter(|m| m.to_string().contains("\"image_url\""))
                .count()
        })
        .unwrap_or(0);
    let tools = req
        .get("tools")
        .and_then(|t| t.as_array())
        .map(|a| a.len())
        .unwrap_or(0);
    let mut seq: Vec<String> = Vec::new();
    if let Some(a) = msgs {
        for m in a {
            let r = m.get("role").and_then(|r| r.as_str()).unwrap_or("?");
            match seq.last_mut() {
                Some(last) => {
                    if let Some((name, k)) = last.rsplit_once('x')
                        && name == r
                        && let Ok(k) = k.parse::<u32>()
                    {
                        *last = format!("{name}x{}", k + 1);
                        continue;
                    }
                    seq.push(r.to_string());
                }
                None => seq.push(r.to_string()),
            }
        }
    }
    format!(
        "msgs={n} chars={chars} images={images} tools={tools} roles=[{}]",
        seq.join(",")
    )
}

impl LlmClient {
    pub fn new(cfg: &LlmCfg) -> Self {
        let mut b = Client::builder()
            .timeout(Duration::from_secs(120))
            .connect_timeout(Duration::from_secs(10))
            .no_proxy();
        if !cfg.proxy.is_empty() {
            match reqwest::Proxy::all(&cfg.proxy) {
                Ok(p) => {
                    tracing::info!(proxy = %cfg.proxy, "LLM 出站走代理");
                    b = Client::builder()
                        .timeout(Duration::from_secs(120))
                        .connect_timeout(Duration::from_secs(10))
                        .proxy(p);
                }
                Err(e) => tracing::warn!(proxy = %cfg.proxy, "代理地址无效（{e}），直连"),
            }
        }
        if provider::resolve(&cfg.provider, &cfg.protocol).is_err() {
            tracing::warn!(
                vendor = %cfg.provider, protocol = %cfg.protocol,
                "协议名无效，回落 chat（请修 [llm].protocol）"
            );
        }
        let providers = provider::resolve_chain(
            &cfg.provider,
            &cfg.protocol,
            &cfg.protocol_fallback,
            &cfg.model,
        );
        let reasoning = match provider::parse_reasoning(&cfg.reasoning) {
            Ok(r) => r,
            Err(e) => {
                tracing::warn!(reasoning = %cfg.reasoning, "思考强度配置无效（{e}），按供应商默认");
                None
            }
        };
        // 小模型档就此解析：留空 = 跟随主档（摘要类调用常常希望更省）
        let reasoning_small = match provider::parse_reasoning(&cfg.reasoning_small) {
            Ok(r) => r,
            Err(e) => {
                tracing::warn!(
                    reasoning = %cfg.reasoning_small,
                    "小模型思考强度配置无效（{e}），跟随主档"
                );
                None
            }
        };
        let chain: Vec<&str> = providers.iter().map(|p| p.name()).collect();
        if reasoning.is_some() {
            let blind: Vec<&str> = providers
                .iter()
                .filter(|p| !p.caps().reasoning)
                .map(|p| p.name())
                .collect();
            if !blind.is_empty() {
                tracing::warn!(
                    protocols = %blind.join(","),
                    "这些协议不支持思考参数，发给它们时思考强度会被忽略"
                );
            }
        }
        tracing::debug!(
            vendor = %cfg.provider, protocols = %chain.join(" → "),
            model = %cfg.model, small_model = %cfg.small_model,
            "LLM 供应商适配器就绪"
        );
        // 思考开启但输出预算太小的预警：思考正文会先烧满 max_tokens，content 拿不到字
        // （实测星火 chat：finish_reason=length、content=""、reasoning_content 占满 4096）。
        if reasoning.is_some_and(|r| r.is_on()) && cfg.max_tokens > 0 && cfg.max_tokens < 8192 {
            tracing::warn!(
                max_tokens = cfg.max_tokens,
                "思考已开启但 max_tokens 偏小：思考正文可能烧满输出预算导致空回复；\
                 建议调大 [llm].max_tokens（≥8192）或降低 [llm].reasoning"
            );
        }
        Self {
            http: b.build().expect("reqwest"),
            providers,
            circuit: Arc::new(Circuit::new()),
            cfg: cfg.clone(),
            reasoning,
            reasoning_small,
            router: Mutex::new(RouterState {
                bad_until: None,
                bad_since: None,
            }),
            cost_today_usd: AtomicU64::new(0),
            day: Mutex::new(today()),
        }
    }

    /// 主协议适配器（日志、能力位判断、以及不需要 failover 的调用）
    fn primary(&self) -> &dyn crate::llm::provider::Provider {
        self.providers[0].as_ref()
    }

    pub fn available(&self) -> bool {
        let has_endpoint = !self.cfg.api_base.is_empty() || self.primary().default_base().is_some();
        has_endpoint && !self.cfg.api_key.is_empty()
    }

    /// 路由决策树（含 bad 冷却 + 成本 cap + 降级链）
    fn pick_tier(&self, kind: RouteKind) -> Tier {
        let preferred = match kind {
            RouteKind::Chitchat | RouteKind::Summarize => Tier::Small,
            RouteKind::Qa | RouteKind::ToolCall => Tier::Base,
            RouteKind::Plan => Tier::Premium,
        };
        // 每日成本 cap：禁 premium
        if self.cost_today() >= DAILY_COST_CAP_USD {
            return Tier::Small;
        }
        let mut router = self.router.lock().unwrap();
        if let Some(until) = router.bad_until {
            if Instant::now() < until {
                return match preferred {
                    Tier::Premium => Tier::Base,
                    _ => Tier::Small,
                };
            }
            router.bad_until = None;
        }
        preferred
    }

    fn cost_today(&self) -> f64 {
        self.cost_today_usd.load(Ordering::Relaxed) as f64 / 1e6
    }

    fn add_cost(&self, usd: f64) {
        let mut day = self.day.lock().unwrap();
        if *day != today() {
            *day = today();
            self.cost_today_usd.store(0, Ordering::Relaxed);
        }
        drop(day);
        self.cost_today_usd
            .fetch_add((usd * 1e6) as u64, Ordering::Relaxed);
    }

    fn mark_bad(&self) {
        let mut router = self.router.lock().unwrap();
        router.bad_until = Some(Instant::now() + Duration::from_millis(BAD_COOLDOWN_MS));
    }

    /// 发送 chat/completions：网络失败重试 1 次（连接抖动/IPv6 假死常见）；
    /// 非 2xx 记录「请求指纹 + 响应 body」便于定位 400；400 且请求含图片时剥图重试一次
    /// （部分模型/网关不支持多模态，是 400 最常见原因之一）；返回响应体与原始文本。
    /// 发一次请求；协议被拒（HTTP 400/404/405/415/422）时按
    /// `[llm].protocol_fallback` 顺序换协议再试，并给失败的协议开熔断。
    async fn post_chat(
        &self,
        req: &ChannelRequest,
        kind: RouteKind,
        conv_id: &str,
        trace_id: &str,
        model: &str,
    ) -> AppResult<(ChatResp, String)> {
        let base = self.cfg.api_base.trim().to_string();
        let mut last: Option<AppError> = None;
        let mut tried = 0usize;
        for prov in &self.providers {
            let proto = prov.name();
            if let Some(secs) = self.circuit.open_for(&self.cfg.provider, &base, proto) {
                tracing::debug!(
                    protocol = proto,
                    cooldown_secs = secs,
                    conv_id,
                    trace_id,
                    "协议熔断中，跳过"
                );
                continue;
            }
            tried += 1;
            match self
                .post_chat_one(prov.as_ref(), req, kind, conv_id, trace_id, model)
                .await
            {
                Ok(v) => {
                    self.circuit
                        .record_success(&self.cfg.provider, &base, proto);
                    return Ok(v);
                }
                Err(AppError::LlmStatus(code, msg)) => {
                    let opened = self
                        .circuit
                        .record_failure(&self.cfg.provider, &base, proto);
                    tracing::warn!(
                        model, kind = ?kind, conv_id, trace_id, protocol = proto, status = code,
                        circuit_opened = opened, body = %msg,
                        "协议被拒，换下一个协议重试"
                    );
                    last = Some(AppError::LlmHttp(format!("{proto} HTTP {code}")));
                }
                Err(e) => return Err(e),
            }
        }
        if tried == 0 {
            return Err(AppError::LlmHttp(format!(
                "所有协议都在熔断冷却中（{}s），稍后重试或检查 [llm].protocol",
                crate::llm::circuit::COOLDOWN_SECS
            )));
        }
        Err(last.unwrap_or_else(|| AppError::LlmHttp("LLM 请求失败：没有可用协议".into())))
    }

    /// 用指定协议发一次请求（网络重试 2 次；400 且带图则剥图重试一次）。
    async fn post_chat_one(
        &self,
        prov: &dyn crate::llm::provider::Provider,
        req: &ChannelRequest,
        kind: RouteKind,
        conv_id: &str,
        trace_id: &str,
        model: &str,
    ) -> AppResult<(ChatResp, String)> {
        let mut req = req.clone();
        // 供应商不支持图片时先摘图，避免明知会 400 还发一次
        if !prov.caps().images && provider::messages_have_images(&req.messages) {
            provider::strip_images_on_messages(&mut req.messages);
            tracing::warn!(
                model,
                provider = prov.name(),
                "供应商不支持图片，已剥离后发送"
            );
        }
        let mut stripped_images = false;
        loop {
            let prepared = prov.prepare(&self.cfg, &req)?;
            let payload = prepared.body;
            let mut resp = None;
            for attempt in 1..=2u32 {
                let mut rb = self.http.post(&prepared.url);
                for (k, v) in &prepared.headers {
                    rb = rb.header(k.as_str(), v.as_str());
                }
                match rb.json(&payload).send().await {
                    Ok(r) => {
                        resp = Some(r);
                        break;
                    }
                    Err(e) => {
                        use std::error::Error as _;
                        let mut src_chain = String::new();
                        let mut src: Option<&(dyn std::error::Error + 'static)> = e.source();
                        while let Some(s) = src {
                            src_chain.push_str(&format!(" <- {s}"));
                            src = s.source();
                        }
                        tracing::error!(
                            model, kind = ?kind, conv_id, trace_id, attempt,
                            error = %e, src = %src_chain,
                            "LLM 请求网络失败"
                        );
                        if attempt == 2 {
                            self.mark_bad();
                            return Err(AppError::LlmHttp(format!("{e}")));
                        }
                        tokio::time::sleep(Duration::from_millis(800)).await;
                    }
                }
            }
            let resp = resp.expect("retry loop ensures Some");
            let status = resp.status();
            let raw = resp.text().await.unwrap_or_default();
            if status.is_success() {
                let body: ChatResp = prov.parse(&raw).map_err(|e| {
                    tracing::error!(model, conv_id, trace_id, error = %e, "LLM 响应解析失败");
                    self.mark_bad();
                    AppError::LlmBadResponse(format!("{e}"))
                })?;
                return Ok((body, raw));
            }
            if status.as_u16() == 400
                && !stripped_images
                && provider::messages_have_images(&req.messages)
            {
                stripped_images = true;
                provider::strip_images_on_messages(&mut req.messages);
                tracing::warn!(
                    model, kind = ?kind, conv_id, trace_id, provider = prov.name(),
                    "HTTP 400 且请求含图片，剥离图片后重试一次"
                );
                continue;
            }
            let code = status.as_u16();
            tracing::error!(
                model, kind = ?kind, conv_id, trace_id, %status,
                shape = %request_shape(&payload),
                body = %crate::logging::truncate(&raw, 600),
                "LLM HTTP 失败"
            );
            // 400/404/405/415/422 = 「这个形态不被接受」，值得换协议再试；
            // 401/403/429/5xx 与协议无关，换协议无用，直接上抛。
            if matches!(code, 400 | 404 | 405 | 415 | 422) {
                return Err(AppError::LlmStatus(
                    code,
                    crate::logging::truncate(&raw, 300),
                ));
            }
            self.mark_bad();
            return Err(AppError::LlmHttp(format!("{} HTTP {status}", prov.name())));
        }
    }

    /// 请求一次；若响应为「空」（由调用方谓词判定）则自动重试 1 次；
    /// 重试仍空则把响应原文留痕进 llm 流 ERROR 并报错。上游偶发 200+空 content
    /// （上下文过长/内部截断），重试通常能拿到正常回复。
    ///
    /// 空回复 + `finish_reason=length` 是「思考烧满输出预算」的指纹：推理正文吃光
    /// max_tokens，content 一个字都拿不到——原样重试只会再烧一遍。此时重试请求
    /// 显式关闭思考（`Reasoning::Off`：星火/Kimi 折成 `thinking.type=disabled`，
    /// effort 族不发 `reasoning_effort`），把输出预算全让给正文。
    async fn chat_with_empty_retry(
        &self,
        req: &ChannelRequest,
        kind: RouteKind,
        conv_id: &str,
        trace_id: &str,
        model: &str,
        is_empty: impl Fn(&ChatResp) -> bool,
    ) -> AppResult<ChatResp> {
        let mut retried = false;
        let mut retry_req = req.clone();
        loop {
            let (b, raw) = self
                .post_chat(&retry_req, kind, conv_id, trace_id, model)
                .await?;
            if !is_empty(&b) {
                return Ok(b);
            }
            let finish = b
                .choices
                .first()
                .and_then(|c| c.finish_reason.clone())
                .unwrap_or_default();
            let reasoning_burned = b
                .choices
                .first()
                .and_then(|c| c.message.reasoning_content.as_deref())
                .map(|s| !s.trim().is_empty())
                .unwrap_or(false);
            if !retried {
                retried = true;
                if finish == "length" {
                    retry_req.reasoning = Some(Reasoning::Off);
                    tracing::error!(
                        model, kind = ?kind, conv_id, trace_id,
                        usage = ?b.usage,
                        finish_reason = ?finish, reasoning_burned,
                        "LLM 空回复且输出被截断（思考烧满预算），重试时关闭思考"
                    );
                } else {
                    tracing::error!(
                        model, kind = ?kind, conv_id, trace_id,
                        usage = ?b.usage,
                        finish_reason = ?finish,
                        "LLM 空回复，自动重试 1 次"
                    );
                }
                continue;
            }
            tracing::error!(
                model, kind = ?kind, conv_id, trace_id,
                body = %crate::logging::truncate(&raw, 600),
                "LLM 空回复（重试后仍空），响应原文已留痕"
            );
            self.mark_bad();
            return Err(AppError::LlmBadResponse("空回复（重试后仍空）".into()));
        }
    }

    /// 非流式补全（群被动窗口 60min，整段返回后按 1200 字符分段）。
    pub async fn complete(
        &self,
        kind: RouteKind,
        messages: &[serde_json::Value],
        json_mode: bool,
        conv_id: &str,
        trace_id: &str,
        db: &Db,
    ) -> AppResult<String> {
        if !self.available() {
            return Err(AppError::LlmHttp(
                "LLM 未配置：缺 api_key，或该供应商必须给 api_base".into(),
            ));
        }
        let tier = self.pick_tier(kind);
        let model = tier.model(&self.cfg).to_string();
        let req = ChannelRequest {
            model: model.clone(),
            messages: messages.to_vec(),
            max_tokens: self.cfg.max_tokens,
            temperature: self.cfg.temperature,
            json_mode,
            tools: Vec::new(),
            reasoning: self.reasoning,
        };
        let mut req = req;
        if req.json_mode && !self.primary().caps().json_mode {
            // 供应商没有 response_format：在最后一条 user 消息尾部补一句硬要求
            if let Some(last) = req.messages.last_mut() {
                let hint = "\n\n（只输出一个 JSON 对象，不要解释文字，不要代码块围栏。）";
                if let Some(s) = last["content"].as_str() {
                    last["content"] = serde_json::json!(format!("{s}{hint}"));
                }
            }
            req.json_mode = false;
        }
        let start = Instant::now();
        tracing::debug!(
            provider = self.primary().name(),
            model, kind = ?kind, tier = ?tier, msgs = messages.len(),
            prompt_chars = messages.iter().map(|m| m.to_string().len()).sum::<usize>(),
            json_mode, conv_id, trace_id, "LLM 请求发出"
        );
        let body = self
            .chat_with_empty_retry(&req, kind, conv_id, trace_id, &model, |b| {
                b.choices
                    .first()
                    .map(|c| c.message.content.is_empty())
                    .unwrap_or(true)
            })
            .await?;
        let content = body
            .choices
            .first()
            .map(|c| c.message.content.clone())
            .unwrap_or_default();
        let latency = start.elapsed().as_millis() as i64;
        let (pt, ct, estimated) = match &body.usage {
            Some(u) => (u.prompt_tokens as i64, u.completion_tokens as i64, 0),
            None => {
                let all: usize = messages.iter().map(|m| m.to_string().len()).sum();
                (
                    (all as i64 + 2) / 3,
                    (content.chars().count() as i64 + 2) / 3,
                    1,
                )
            }
        };
        let cost = (pt as f64 / 1e6 + ct as f64 / 1e6) * tier.cost_per_mtok();
        self.add_cost(cost);
        tracing::debug!(
            model, kind = ?kind, conv_id, trace_id, latency_ms = latency,
            prompt_tokens = pt, completion_tokens = ct, estimated, cost_usd = format!("{cost:.6}"),
            reply_chars = content.chars().count(),
            reply = %crate::logging::truncate(&content, 300),
            "LLM 回复完成"
        );
        let ts = crate::store::db::Db::now_ms();
        let _ = db.lock().execute(
            "INSERT INTO route_log(ts, conv_id, trace_id, tier, model, kind, ok, ttft_ms, latency_ms, prompt_tokens, completion_tokens, estimated) VALUES(?1,?2,?3,?4,?5,?6,1,?7,?7,?8,?9,?10)",
            params![ts, conv_id, trace_id, format!("{tier:?}"), model, format!("{kind:?}"), latency.min(SLO_FIRST_TOKEN_MS as i64), latency, pt, ct, estimated],
        );
        let _ = db.lock().execute(
            "INSERT INTO cost_ledger(day, conv_id, tier, cost_usd, prompt_tokens, completion_tokens, estimated, ts) VALUES(?1,?2,?3,?4,?5,?6,?7,?1)",
            params![today(), conv_id, format!("{tier:?}"), cost, pt, ct, estimated],
        );
        Ok(content)
    }

    /// 带 function-calling 的补全（直答工具循环用）。
    /// content 为空且 tool_calls 非空 = 模型请求调工具；两者皆空视为异常。
    pub async fn complete_with_tools(
        &self,
        kind: RouteKind,
        messages: &[serde_json::Value],
        tools: &[serde_json::Value],
        conv_id: &str,
        trace_id: &str,
        db: &Db,
    ) -> AppResult<LlmOut> {
        if !self.available() {
            return Err(AppError::LlmHttp(
                "LLM 未配置（api_base/api_key 为空）".into(),
            ));
        }
        let tier = self.pick_tier(kind);
        let model = tier.model(&self.cfg).to_string();
        if !tools.is_empty() && !self.primary().caps().tools {
            return Err(AppError::ParamError(format!(
                "供应商 {} 不支持工具调用，但本轮请求带 {} 个工具",
                self.primary().name(),
                tools.len()
            )));
        }
        let req = ChannelRequest {
            model: model.clone(),
            messages: messages.to_vec(),
            max_tokens: self.cfg.max_tokens,
            temperature: self.cfg.temperature,
            json_mode: false,
            tools: tools.to_vec(),
            reasoning: self.reasoning,
        };
        let start = Instant::now();
        tracing::debug!(
            provider = self.primary().name(),
            model, kind = ?kind, tier = ?tier, msgs = messages.len(), tools = tools.len(),
            conv_id, trace_id, "LLM 工具循环请求"
        );
        let body = self
            .chat_with_empty_retry(&req, kind, conv_id, trace_id, &model, |b| {
                let empty = b
                    .choices
                    .first()
                    .map(|c| c.message.content.trim().is_empty())
                    .unwrap_or(true);
                let no_calls = b
                    .choices
                    .first()
                    .and_then(|c| c.message.tool_calls.as_ref())
                    .map(|t| t.is_empty())
                    .unwrap_or(true);
                empty && no_calls
            })
            .await?;
        let msg = body.choices.first().map(|c| &c.message);
        let content = msg.map(|m| m.content.clone()).unwrap_or_default();
        let tool_calls: Vec<ToolCallOut> = msg
            .and_then(|m| m.tool_calls.as_ref())
            .map(|calls| {
                calls
                    .iter()
                    .enumerate()
                    .filter_map(|(i, c)| {
                        let f = c.function.as_ref()?;
                        Some(ToolCallOut {
                            id: c.id.clone().unwrap_or_else(|| format!("call_{}", i)),
                            name: f.name.clone(),
                            arguments: if f.arguments.is_empty() {
                                "{}".into()
                            } else {
                                f.arguments.clone()
                            },
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        let latency = start.elapsed().as_millis() as i64;
        let (pt, ct, estimated) = match &body.usage {
            Some(u) => (u.prompt_tokens as i64, u.completion_tokens as i64, 0),
            None => {
                let all: usize = messages.iter().map(|m| m.to_string().len()).sum::<usize>()
                    + tools.iter().map(|t| t.to_string().len()).sum::<usize>();
                (
                    (all as i64 + 2) / 3,
                    (content.chars().count() as i64 + 2) / 3,
                    1,
                )
            }
        };
        let cost = (pt as f64 / 1e6 + ct as f64 / 1e6) * tier.cost_per_mtok();
        self.add_cost(cost);
        tracing::debug!(
            model, kind = ?kind, conv_id, trace_id, latency_ms = latency,
            prompt_tokens = pt, completion_tokens = ct, estimated,
            cost_usd = format!("{cost:.6}"), tool_calls = tool_calls.len(),
            reply_chars = content.chars().count(),
            reply = %crate::logging::truncate(&content, 300),
            "LLM 工具循环回复"
        );
        let ts = crate::store::db::Db::now_ms();
        let _ = db.lock().execute(
            "INSERT INTO route_log(ts, conv_id, trace_id, tier, model, kind, ok, ttft_ms, latency_ms, prompt_tokens, completion_tokens, estimated) VALUES(?1,?2,?3,?4,?5,?6,1,?7,?7,?8,?9,?10)",
            params![ts, conv_id, trace_id, format!("{tier:?}"), model, format!("{kind:?}"), latency.min(SLO_FIRST_TOKEN_MS as i64), latency, pt, ct, estimated],
        );
        let _ = db.lock().execute(
            "INSERT INTO cost_ledger(day, conv_id, tier, cost_usd, prompt_tokens, completion_tokens, estimated, ts) VALUES(?1,?2,?3,?4,?5,?6,?7,?1)",
            params![today(), conv_id, format!("{tier:?}"), cost, pt, ct, estimated],
        );
        Ok(LlmOut {
            finish_reason: body
                .choices
                .first()
                .and_then(|c| c.finish_reason.clone())
                .unwrap_or_default(),
            content,
            tool_calls,
        })
    }

    /// 小模型摘要/闲聊快捷入口（tier=Small）。
    pub async fn complete_small(&self, prompt: &str) -> Result<String, String> {
        if !self.available() {
            return Err("LLM 未配置".into());
        }
        let req = ChannelRequest {
            model: self.cfg.small_model.clone(),
            messages: vec![serde_json::json!({"role": "user", "content": prompt})],
            max_tokens: 1024,
            temperature: self.cfg.temperature,
            json_mode: false,
            tools: Vec::new(),
            reasoning: self.reasoning_small.or(self.reasoning),
        };
        let prepared = self
            .primary()
            .prepare(&self.cfg, &req)
            .map_err(|e| e.to_string())?;
        let mut rb = self.http.post(&prepared.url);
        for (k, v) in &prepared.headers {
            rb = rb.header(k.as_str(), v.as_str());
        }
        let resp = rb
            .json(&prepared.body)
            .send()
            .await
            .map_err(|e| format!("{e}"))?;
        if !resp.status().is_success() {
            return Err(format!("{} HTTP {}", self.primary().name(), resp.status()));
        }
        let raw = resp.text().await.map_err(|e| format!("{e}"))?;
        let body = self.primary().parse(&raw).map_err(|e| e.to_string())?;
        Ok(body
            .choices
            .first()
            .map(|c| c.message.content.clone())
            .unwrap_or_default())
    }

    /// QQ 回复分段：≤1200 字符 → 2~3 段（段间由 session 层 msg_seq 递增 + ≥1s 节流）。
    pub fn split_reply(text: &str) -> Vec<String> {
        let chars: Vec<char> = text.chars().collect();
        if chars.len() <= SEGMENT_MAX_CHARS {
            return vec![text.to_string()];
        }
        let n = chars.len().div_ceil(SEGMENT_MAX_CHARS);
        let n = n.min(3);
        let per = chars.len().div_ceil(n);
        let mut out = Vec::new();
        let mut i = 0;
        while i < chars.len() {
            let end = (i + per).min(chars.len());
            out.push(chars[i..end].iter().collect());
            i = end;
            if out.len() == n {
                break;
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn test_split_reply() {
        let long: String = "好".repeat(3000);
        let segs = LlmClient::split_reply(&long);
        assert_eq!(segs.len(), 3);
        assert!(segs.iter().all(|s| s.chars().count() <= 1200));
        let joined: String = segs.concat();
        assert_eq!(joined.chars().count(), 3000);
    }
}

#[cfg(test)]
mod request_shape_tests {
    use super::*;

    fn req_with_image() -> serde_json::Value {
        serde_json::json!({
            "model": "m",
            "messages": [
                {"role": "system", "content": "s"},
                {"role": "user", "content": [
                    {"type": "text", "text": "看图"},
                    {"type": "image_url", "image_url": {"url": "data:image/png;base64,AAA"}}
                ]}
            ]
        })
    }

    #[test]
    fn shape_counts_images_and_compresses_roles() {
        let shape = request_shape(&req_with_image());
        assert!(shape.contains("msgs=2"), "{shape}");
        assert!(shape.contains("images=1"), "{shape}");
        assert!(shape.contains("roles=[system,user]"), "{shape}");
    }
}
