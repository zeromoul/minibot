//! 协议适配层（两个正交维度，别混）：
//!
//! - **供应商** `[llm].provider`：openai / deepseek / qwen / anthropic / gemini …
//!   决定端点与鉴权口径，纯文本，只用于显示与「推断默认协议」。
//! - **线协议** `[llm].protocol`：chat（OpenAI Chat Completions）/ responses /
//!   anthropic / gemini，决定请求体与响应长什么样。留空 = 按供应商推断。
//!
//! 所以「另一家供应商但也说 Responses 协议」= `provider = "某某"` + `protocol = "responses"`，
//! 不需要为它新写适配器。
//!
//! 内部一切上层代码（runtime / planner / dream / tools）只认 `ChatResp` 与
//! OpenAI 风格的 `messages`（role: system|user|assistant|tool）；新增一种**协议**
//! 才需要实现本文件的 `Provider` trait 并在 `for_protocol` 注册。

use serde_json::Value;

use crate::config::LlmCfg;
use crate::error::{AppError, AppResult};
use crate::llm::client::ChatResp;

pub mod anthropic;
pub mod gemini;
pub mod openai;
pub mod responses;
pub mod xfyun;

/// 未配置 `[llm].provider` 时的默认供应商（OpenAI 兼容族，覆盖 DeepSeek / Moonshot /
/// 智谱 / 通义 / OpenRouter / Ollama / vLLM / LM Studio 等绝大多数网关）。
pub const DEFAULT_PROVIDER: &str = "openai";

/// 未配置 `[llm].protocol` 且供应商无法归类时的默认协议。
pub const DEFAULT_PROTOCOL: &str = "chat";

/// 思考强度（`[llm].reasoning`）。`None` = 不发任何思考参数，交给供应商默认。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reasoning {
    /// 关掉思考（chat → 不发 reasoning_effort，原生开关发 disabled；anthropic → 版本允许时显式 disabled）
    Off,
    /// 极低档（OpenAI 语义词；DashScope 需转成 `minimum`，DeepSeek 视同 low）
    Minimal,
    Low,
    Medium,
    High,
    /// 超高（gpt-5 系 / responses 支持）
    XHigh,
    /// 最高档
    Max,
    /// 把「想多久」交给模型（anthropic adaptive / gemini 动态思考）
    Adaptive,
    /// 直接给预算 tokens（anthropic / gemini 用得上；OpenAI 系按量级折成档位）
    Budget(u32),
}

impl Reasoning {
    /// OpenAI 风格 effort 字面量（chat 的 `reasoning_effort` / responses 的 `reasoning.effort`）
    pub fn effort(self) -> &'static str {
        match self {
            Reasoning::Off => "none",
            Reasoning::Minimal => "minimal",
            Reasoning::Low => "low",
            Reasoning::Medium => "medium",
            Reasoning::High => "high",
            Reasoning::XHigh => "xhigh",
            Reasoning::Max | Reasoning::Budget(_) => "max",
            Reasoning::Adaptive => "high",
        }
    }

    /// 是否是「要思考」的档位（Off 之外都算）。
    pub fn is_on(self) -> bool {
        !matches!(self, Reasoning::Off)
    }

    /// 配置里写的那个词（校验用；与 wire 字面量分开——adaptive 的 wire 会退化成 high）
    pub fn word(self) -> &'static str {
        match self {
            Reasoning::Off => "off",
            Reasoning::Minimal => "minimal",
            Reasoning::Low => "low",
            Reasoning::Medium => "medium",
            Reasoning::High => "high",
            Reasoning::XHigh => "xhigh",
            Reasoning::Max => "max",
            Reasoning::Adaptive => "adaptive",
            Reasoning::Budget(_) => "budget",
        }
    }

    /// 思考预算 tokens（anthropic `thinking.budget_tokens` / gemini `thinkingBudget`）
    pub fn budget_tokens(self) -> u32 {
        match self {
            Reasoning::Off | Reasoning::Adaptive => 0,
            Reasoning::Minimal => 512,
            Reasoning::Low => 1024,
            Reasoning::Medium => 4096,
            Reasoning::High => 16384,
            Reasoning::XHigh => 24576,
            Reasoning::Max => 32768,
            Reasoning::Budget(n) => n,
        }
    }
}

/// 某个协议接受的档位词表（`config check` 据此提示；与 OpenAI/Anthropic 官方取值对齐）。
pub fn effort_values(protocol: &str) -> &'static [&'static str] {
    match protocol {
        "anthropic" => &["off", "low", "medium", "high", "adaptive"],
        // OpenAI 官方与讯飞星火都只到 high（星火的 effort 是 none/low/medium/high/max）
        "responses" => &["off", "minimal", "low", "medium", "high"],
        "gemini" => &["off", "low", "medium", "high"],
        // chat 是供应商无关的宽松集合：具体字面量交给 wire_effort 重映射
        _ => &["off", "minimal", "low", "medium", "high", "xhigh", "max"],
    }
}

/// 校验「协议 + 档位」组合是否成立；不成立返回人话原因（`config check` 用）。
pub fn check_reasoning(protocol: &str, vendor: &str, r: Reasoning) -> Option<String> {
    let word = match r {
        Reasoning::Off => return None,
        Reasoning::Budget(_) => return None,
        // 用配置词而非 wire 字面量：adaptive 的 wire 是 high，但 chat 协议本就不认它
        other => other.word(),
    };
    // 讯飞星火的 responses 认 none/low/medium/high/max（有 max，没有 minimal/xhigh）
    let allowed: &[&str] = if protocol == "responses" && is_xfyun(vendor) {
        &["off", "low", "medium", "high", "max"]
    } else {
        effort_values(protocol)
    };
    if allowed.contains(&word) {
        return None;
    }
    Some(format!(
        "协议 {protocol} 不接受档位 {word}（可选 {}，或直接写预算 tokens 数）",
        allowed.join(" / ")
    ))
}

/// chat 协议的 `reasoning_effort` 实际字面量：按供应商做别名重映射。
///
/// 照 nanobot `openai_compat_provider.py:900-935` 的实测差异：
/// DashScope 认 `minimum` 不认 `minimal`（会 400）；DeepSeek 没有 minimal，视同 low；
/// `off` 一律不发（原生开关另走 `thinking` / `enable_thinking`）。
pub fn wire_effort(vendor: &str, r: Reasoning) -> Option<&'static str> {
    let v = vendor.trim().to_ascii_lowercase();
    match r {
        Reasoning::Off => None,
        Reasoning::Minimal if matches!(v.as_str(), "dashscope" | "qwen" | "aliyun") => {
            Some("minimum")
        }
        Reasoning::Minimal if v == "deepseek" => Some("low"),
        other => Some(other.effort()),
    }
}

/// 原生思考开关形态（照 nanobot `_MODEL_THINKING_STYLES`，2026-11 的模型型号）。
pub fn thinking_style(vendor: &str, model: &str) -> Option<&'static str> {
    // 供应商级别的原生开关：与模型名无关（星火整族都是 {"thinking":{"type":…}}），
    // 模型名随时会增删，所以这里按供应商判，不列举型号。
    if is_xfyun(vendor) {
        return Some("thinking_type");
    }
    let m = model.trim().to_ascii_lowercase();
    if m.contains("kimi") || m.contains("moonshot") || m.contains("mimo") {
        return Some("thinking_type");
    }
    if m.starts_with("glm-4.6")
        || m.starts_with("glm-4.7")
        || m.starts_with("glm-5")
        || m.contains("-glm-4.6")
        || m.contains("-glm-5")
    {
        return Some("thinking_type");
    }
    if m.contains("qwen3.5") || m.contains("qwen3.6") || m.contains("qwen3.7") {
        return Some("enable_thinking");
    }
    None
}

/// 原生开关与 `reasoning_effort` 互斥的模型（Kimi 同时给两个会被拒）。
pub fn native_only_reasoning(vendor: &str, model: &str) -> bool {
    matches!(thinking_style(vendor, model), Some("thinking_type"))
}

/// 这些模型的温度由服务端接管或直接拒收（照 nanobot `_supports_temperature`）。
pub fn supports_temperature(vendor: &str, model: &str, r: Option<Reasoning>) -> bool {
    // 星火整族都不接受显式温度（只认固定值 1）——按供应商判，不看型号
    if is_xfyun(vendor) {
        return false;
    }
    let m = model.trim().to_ascii_lowercase();
    if m.contains("kimi-k3") {
        return false;
    }
    if m.contains("gpt-6") {
        return matches!(r, Some(Reasoning::Off)) || r.is_none();
    }
    !(m.contains("gpt-5") || m.contains("o1") || m.contains("o3") || m.contains("o4"))
}

/// Claude 模型版本 `(major, minor)`，形如 `claude-opus-4-7` / `claude-sonnet-5`。
pub fn claude_version(model: &str) -> Option<(u32, u32)> {
    let m = model.trim().to_ascii_lowercase();
    let family = ["opus", "sonnet", "haiku", "fable", "mythos"]
        .iter()
        .find(|f| m.contains(*f))?;
    let rest = &m[m.find(family)? + family.len()..];
    let digits: String = rest
        .trim_start_matches(['-', '_', '.', '@'])
        .chars()
        .take_while(|c| c.is_ascii_digit() || *c == '-' || *c == '.')
        .collect();
    let mut parts = digits
        .split(['-', '.'])
        .filter(|p| !p.is_empty())
        .map(|p| p.parse::<u32>().unwrap_or(0));
    let major = parts.next()?;
    let minor = parts.next().unwrap_or(0);
    Some((major, minor))
}

fn version_at_least(model: &str, table: &[(&str, (u32, u32))]) -> bool {
    let Some((major, minor)) = claude_version(model) else {
        return false;
    };
    let m = model.trim().to_ascii_lowercase();
    table
        .iter()
        .any(|(family, min)| m.contains(family) && (major, minor) >= *min)
}

/// 只能用 adaptive thinking（手动 budget 会被拒）的 Claude 版本：opus ≥ 4.7、sonnet/fable/mythos ≥ 5.0。
pub fn claude_adaptive_only(model: &str) -> bool {
    version_at_least(
        model,
        &[
            ("opus", (4, 7)),
            ("sonnet", (5, 0)),
            ("fable", (5, 0)),
            ("mythos", (5, 0)),
        ],
    )
}

/// 默认就思考、必须显式 `{"type":"disabled"}` 才关得掉的 Claude 版本：opus ≥ 5.0、sonnet ≥ 5.0。
pub fn claude_thinking_disable_supported(model: &str) -> bool {
    version_at_least(model, &[("opus", (5, 0)), ("sonnet", (5, 0))])
}

/// 抽样参数已废弃（不许发 temperature）的 Claude 型号。
pub fn claude_sampling_deprecated(model: &str) -> bool {
    model.trim().to_ascii_lowercase().contains("mythos-preview")
}

/// 解析 `[llm].reasoning`：空串 → `Ok(None)`；off/low/medium/high → 档位；纯数字 → 预算 tokens。
pub fn parse_reasoning(raw: &str) -> AppResult<Option<Reasoning>> {
    let s = raw.trim().to_ascii_lowercase();
    if s.is_empty() {
        return Ok(None);
    }
    let r = match s.as_str() {
        "off" | "none" | "disable" | "disabled" | "0" => Reasoning::Off,
        "minimal" | "minimum" => Reasoning::Minimal,
        "low" => Reasoning::Low,
        "medium" | "mid" => Reasoning::Medium,
        "high" => Reasoning::High,
        "xhigh" | "x-high" | "extra-high" => Reasoning::XHigh,
        "max" | "maximum" | "ultra" => Reasoning::Max,
        "adaptive" | "auto" => Reasoning::Adaptive,
        other => match other.parse::<u32>() {
            Ok(n) => Reasoning::Budget(n.min(100_000)),
            Err(_) => {
                return Err(AppError::ParamError(format!(
                    "[llm].reasoning 不认识：{raw}（可选 off / minimal / low / medium / high / xhigh / max / adaptive，或思考预算 tokens 数）"
                )));
            }
        },
    };
    Ok(Some(r))
}

/// 一个待发送的请求（已归一化到内部形态：messages 是 OpenAI 风格的角色序列）。
#[derive(Debug, Clone)]
pub struct ChannelRequest {
    pub model: String,
    pub messages: Vec<Value>,
    pub max_tokens: u32,
    pub temperature: f32,
    /// 要求严格 JSON 输出（直答结果协议 / planner 节点解析用）。
    pub json_mode: bool,
    /// OpenAI function-calling 形态的工具定义；空 = 不带工具。
    pub tools: Vec<Value>,
    /// 思考强度；`None` = 完全不发思考参数（供应商默认行为）
    pub reasoning: Option<Reasoning>,
}

/// 供应商准备好的出站请求：URL、鉴权头、供应商自有 body。
#[derive(Debug)]
pub struct Prepared {
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Value,
}

/// 供应商能力位：上层据此决定「要不要降级重试」，不据此改变业务逻辑。
#[derive(Debug, Clone, Copy)]
pub struct Caps {
    /// 是否接受内联图片（data URI / base64 分片）。
    pub images: bool,
    /// 是否支持强制 JSON 输出（否则由提示词兜底）。
    pub json_mode: bool,
    /// 是否支持工具调用。
    pub tools: bool,
    /// 是否支持思考强度/预算旋钮
    pub reasoning: bool,
}

/// 协议适配器。实现方只需做三件事：拼 URL/鉴权、翻译请求体、归一化响应。
pub(crate) trait Provider: Send + Sync {
    /// 协议标识（`[llm].protocol` 归一后的值：chat / responses / anthropic / gemini）。
    fn name(&self) -> &'static str;
    fn caps(&self) -> Caps;
    /// 该供应商的官方默认端点（None = 必须由 `[llm].api_base` 显式指定，如 OpenAI 兼容族）。
    /// `available()` 与 `config check` 都据此判断「api_base 留空是否可接受」。
    fn default_base(&self) -> Option<&'static str> {
        None
    }
    /// 构造出站请求。`cfg.api_base` 为空时实现方应回落到 `default_base()`。
    fn prepare(&self, cfg: &LlmCfg, req: &ChannelRequest) -> AppResult<Prepared>;
    /// 把供应商响应体解析成内部 `ChatResp`（choices[0] 必须存在，content 可为空串）。
    fn parse(&self, raw: &str) -> AppResult<ChatResp>;
}

/// 支持的线协议（`[llm].protocol` 取值范围，`config check` 与 CLI 提示共用）。
pub const PROTOCOLS: &[&str] = &["chat", "responses", "anthropic", "gemini"];

/// 已知供应商名（用于「未知供应商」提示；不是白名单，写别的也能跑）。
pub fn known_vendor(vendor: &str) -> bool {
    matches!(
        vendor.trim().to_ascii_lowercase().as_str(),
        "" | "openai"
            | "openai-compatible"
            | "compatible"
            | "deepseek"
            | "moonshot"
            | "kimi"
            | "qwen"
            | "dashscope"
            | "zhipu"
            | "glm"
            | "openrouter"
            | "ollama"
            | "vllm"
            | "lmstudio"
            | "xai"
            | "groq"
            | "together"
            | "fireworks"
            | "siliconflow"
            | "anthropic"
            | "claude"
            | "gemini"
            | "google"
            | "vertex"
            | "xfyun"
            | "xf"
            | "iflytek"
            | "spark"
            | "xinghuo"
            | "responses"
            | "openai-responses"
            | "oai-responses"
            | "responses-api"
    )
}

/// 讯飞星辰 MaaS（星火）：chat 在 `/v2`、responses 在 `/v1`，两个不同前缀。
pub fn is_xfyun(vendor: &str) -> bool {
    matches!(
        vendor.trim().to_ascii_lowercase().as_str(),
        "xfyun" | "xf" | "iflytek" | "spark" | "xinghuo"
    )
}

/// 只认 `max_completion_tokens`、传 `max_tokens` 无效果的模型（讯飞星火实测）。
/// 该协议/供应商是否必须用 `max_completion_tokens` 而非 `max_tokens`。
///
/// 星火整族都是这个契约（与型号无关），其它供应商走 `[llm].token_field` 覆盖。
pub fn needs_max_completion_tokens(vendor: &str) -> bool {
    is_xfyun(vendor)
}

/// 供应商名 → 默认协议（`[llm].protocol` 留空时用）。
///
/// 只对「协议明显不同」的三家特判；其余供应商（DeepSeek / 通义 / Ollama / 自建网关…）
/// 一律按 Chat Completions 处理——这与供应商名写得对不对无关。
pub fn vendor_default_protocol(vendor: &str) -> &'static str {
    match vendor.trim().to_ascii_lowercase().as_str() {
        "responses" | "openai-responses" | "oai-responses" | "responses-api" => "responses",
        "anthropic" | "claude" => "anthropic",
        "gemini" | "google" | "vertex" => "gemini",
        _ => DEFAULT_PROTOCOL,
    }
}

/// 协议别名 → 规范名（`PROTOCOLS` 里的静态串）；不认识返回 None。
pub fn canonical_protocol(name: &str) -> Option<&'static str> {
    match name.trim().to_ascii_lowercase().as_str() {
        "" | "chat" | "openai" | "openai-chat" | "completions" | "chat-completions" => Some("chat"),
        "responses" | "openai-responses" | "oai-responses" | "responses-api" => Some("responses"),
        "anthropic" | "messages" | "claude" => Some("anthropic"),
        "gemini" | "generatecontent" | "google" | "vertex" => Some("gemini"),
        _ => None,
    }
}

/// 每模型自动协议：推理模型（gpt-5 / gpt-6 / o1 / o3 / o4）在 OpenAI 系供应商上
/// 优先走 Responses 协议——Chat Completions 对这类模型缺 reasoning 回放，
/// 工具调用也更容易被拒。别家供应商模型名可能重名，故只对 OpenAI 系生效。
pub fn model_preferred_protocol(vendor: &str, model: &str) -> Option<&'static str> {
    let v = vendor.trim().to_ascii_lowercase();
    let openai_family = matches!(
        v.as_str(),
        "" | "openai"
            | "openai-compatible"
            | "compatible"
            | "responses"
            | "openai-responses"
            | "oai-responses"
            | "responses-api"
            | "openrouter"
    );
    if !openai_family {
        return None;
    }
    let m = model.trim().to_ascii_lowercase();
    // 段级匹配：OpenRouter 之类写 `openai/gpt-6`，只匹配首段会漏
    let hit = ["gpt-5", "gpt-6", "o1", "o3", "o4"]
        .iter()
        .any(|p| m.split(['/', ':']).any(|seg| seg.starts_with(p)));
    hit.then_some("responses")
}

/// 协议链：主协议 → `[llm].protocol_fallback` →（Responses 主协议时自动补 chat 兜底）。
///
/// 返回顺序即重试顺序；已去重、已剔除不认识的协议名。
pub fn protocols_for(
    vendor: &str,
    protocol: &str,
    fallback: &[String],
    model: &str,
) -> Vec<&'static str> {
    let primary = if protocol.trim().is_empty() {
        model_preferred_protocol(vendor, model).unwrap_or_else(|| vendor_default_protocol(vendor))
    } else {
        canonical_protocol(protocol).unwrap_or(DEFAULT_PROTOCOL)
    };
    let mut out: Vec<&'static str> = vec![primary];
    for f in fallback {
        if let Some(p) = canonical_protocol(f)
            && !out.contains(&p)
        {
            out.push(p);
        }
    }
    // OpenAI 系：Responses 失败时 Chat Completions 几乎总能接住（nanobot 的 allows_chat_fallback）
    if primary == "responses" && !out.contains(&"chat") {
        out.push("chat");
    }
    out
}

/// 按协议链造适配器（保证至少主协议一个；不认识的 fallback 已在 `protocols_for` 剔除）。
pub(crate) fn resolve_chain(
    vendor: &str,
    protocol: &str,
    fallback: &[String],
    model: &str,
) -> Vec<Box<dyn Provider>> {
    let names = protocols_for(vendor, protocol, fallback, model);
    let mut out: Vec<Box<dyn Provider>> = Vec::with_capacity(names.len());
    for n in names {
        if let Some(p) = for_protocol(n, vendor) {
            out.push(p);
        }
    }
    if out.is_empty() {
        let quirks = if is_xfyun(vendor) {
            xfyun::CHAT
        } else {
            openai::GENERIC
        };
        out.push(Box::new(openai::OpenAi::new(quirks)));
    }
    out
}

/// 按协议名取适配器；别名已归一（大小写不敏感）。空串 = chat。
pub(crate) fn for_protocol(name: &str, vendor: &str) -> Option<Box<dyn Provider>> {
    // 有专属怪癖的供应商在自己的文件里实现协议（供应商 × 协议组合）
    if is_xfyun(vendor) {
        return xfyun::for_protocol(name);
    }
    match name.trim().to_ascii_lowercase().as_str() {
        "" | "chat" | "openai" | "openai-chat" | "completions" | "chat-completions" => {
            Some(Box::new(openai::OpenAi::new(openai::GENERIC)))
        }
        "responses" | "openai-responses" | "oai-responses" | "responses-api" => {
            Some(Box::new(responses::Responses::new(responses::GENERIC)))
        }
        "anthropic" | "messages" | "claude" => Some(Box::new(anthropic::Anthropic)),
        "gemini" | "generatecontent" | "google" | "vertex" => Some(Box::new(gemini::Gemini)),
        _ => None,
    }
}

/// 选定适配器：`protocol` 非空以它为准，留空则按供应商推断。
pub(crate) fn resolve(provider: &str, protocol: &str) -> AppResult<Box<dyn Provider>> {
    let proto = if protocol.trim().is_empty() {
        vendor_default_protocol(provider)
    } else {
        protocol.trim()
    };
    for_protocol(proto, provider).ok_or_else(|| {
        AppError::ParamError(format!(
            "[llm].protocol 不认识：{proto}（可选 {}）",
            PROTOCOLS.join(" / ")
        ))
    })
}

// ───────────────── 共用小工具（供三家实现复用）─────────────────

/// 从 messages 里挑出系统提示（system 角色可能多条，按顺序合并）。
pub(crate) fn split_system(messages: &[Value]) -> (String, Vec<Value>) {
    let mut sys = String::new();
    let mut rest = Vec::with_capacity(messages.len());
    for m in messages {
        if m["role"].as_str() == Some("system") {
            let text = content_text(&m["content"]);
            if !text.is_empty() {
                if !sys.is_empty() {
                    sys.push_str("\n\n");
                }
                sys.push_str(&text);
            }
        } else {
            rest.push(m.clone());
        }
    }
    (sys, rest)
}

/// content 可能是字符串，也可能是 OpenAI 分片数组（text / image_url）。
pub(crate) fn content_text(content: &Value) -> String {
    if let Some(s) = content.as_str() {
        return s.to_string();
    }
    let mut out = String::new();
    if let Some(arr) = content.as_array() {
        for part in arr {
            if let Some(t) = part["text"].as_str() {
                if !out.is_empty() {
                    out.push('\n');
                }
                out.push_str(t);
            }
        }
    }
    out
}

/// 拆 `data:image/png;base64,xxxx` → (mime, base64)。
pub(crate) fn split_data_uri(uri: &str) -> Option<(String, String)> {
    let rest = uri.strip_prefix("data:")?;
    let (meta, data) = rest.split_once(',')?;
    let mime = meta.split(';').next().unwrap_or("image/png");
    if meta.contains("base64") {
        Some((mime.to_string(), data.to_string()))
    } else {
        None
    }
}

/// 把 messages 里所有图片分片摘掉（换成一句说明文本），用于「上游不支持图片」降级。
pub(crate) fn strip_images_on_messages(messages: &mut [Value]) {
    for m in messages.iter_mut() {
        let Some(arr) = m["content"].as_array_mut() else {
            continue;
        };
        let mut kept: Vec<Value> = Vec::with_capacity(arr.len());
        let mut dropped = 0usize;
        for part in arr.drain(..) {
            if part["type"].as_str() == Some("image_url") {
                dropped += 1;
            } else {
                kept.push(part);
            }
        }
        if dropped > 0 {
            kept.push(serde_json::json!({
                "type": "text",
                "text": format!("（图片×{dropped} 已省略：当前模型不支持图片输入）")
            }));
        }
        m["content"] = Value::Array(kept);
    }
}

/// messages 里是否含图片分片。
pub(crate) fn messages_have_images(messages: &[Value]) -> bool {
    messages.iter().any(|m| {
        m["content"]
            .as_array()
            .map(|arr| arr.iter().any(|p| p["type"].as_str() == Some("image_url")))
            .unwrap_or(false)
    })
}

/// 归一化 finish_reason：各家取值不同，上层只关心 stop / length / tool_calls。
pub(crate) fn map_finish_reason(raw: &str) -> String {
    match raw {
        "" => String::new(),
        "end_turn" | "end" | "STOP" | "stop" | "complete" | "finished" => "stop".into(),
        "max_tokens" | "MAX_TOKENS" | "length" => "length".into(),
        "tool_use" | "tool_calls" | "function_call" => "tool_calls".into(),
        other => other.to_string(),
    }
}

/// 从工具定义（OpenAI `{type:function,function:{name,description,parameters}}`）取三要素。
pub(crate) fn tool_parts(t: &Value) -> Option<(String, String, Value)> {
    let f = if t["function"].is_object() {
        &t["function"]
    } else {
        t
    };
    let name = f["name"].as_str()?.to_string();
    let desc = f["description"].as_str().unwrap_or("").to_string();
    let params = f
        .get("parameters")
        .or_else(|| f.get("input_schema"))
        .cloned()
        .unwrap_or_else(|| serde_json::json!({"type": "object", "properties": {}}));
    Some((name, desc, params))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn aliases_map_to_expected_protocols() {
        assert_eq!(for_protocol("", "").unwrap().name(), "chat");
        assert_eq!(for_protocol("chat", "").unwrap().name(), "chat");
        assert_eq!(for_protocol("completions", "").unwrap().name(), "chat");
        assert_eq!(for_protocol("Claude", "").unwrap().name(), "anthropic");
        assert_eq!(for_protocol("gemini", "").unwrap().name(), "gemini");
        assert_eq!(
            for_protocol("openai-responses", "").unwrap().name(),
            "responses"
        );
        assert!(for_protocol("nope", "").is_none());
    }

    #[test]
    fn vendors_infer_a_default_protocol() {
        // 供应商名与协议解耦：新供应商只要说 openai 兼容，就按 chat 走
        assert_eq!(vendor_default_protocol("deepseek"), "chat");
        assert_eq!(vendor_default_protocol("qwen"), "chat");
        assert_eq!(vendor_default_protocol("some-new-vendor"), "chat");
        assert_eq!(vendor_default_protocol("claude"), "anthropic");
        assert_eq!(vendor_default_protocol("responses"), "responses");
        assert!(known_vendor("deepseek") && !known_vendor("nobody"));
    }

    #[test]
    fn system_messages_are_collected_in_order() {
        let msgs = vec![
            json!({"role": "system", "content": "A"}),
            json!({"role": "user", "content": "hi"}),
            json!({"role": "system", "content": "B"}),
        ];
        let (sys, rest) = split_system(&msgs);
        assert_eq!(sys, "A\n\nB");
        assert_eq!(rest.len(), 1);
    }

    #[test]
    fn images_are_stripped_with_a_note() {
        let mut msgs = vec![json!({"role": "user", "content": [
            {"type": "text", "text": "看图"},
            {"type": "image_url", "image_url": {"url": "data:image/png;base64,AAA"}},
        ]})];
        assert!(messages_have_images(&msgs));
        strip_images_on_messages(&mut msgs);
        assert!(!messages_have_images(&msgs));
        let txt = msgs[0]["content"].to_string();
        assert!(txt.contains("图片×1 已省略"), "{txt}");
    }

    #[test]
    fn data_uri_is_split_into_mime_and_payload() {
        let (mime, data) = split_data_uri("data:image/jpeg;base64,QUJD").unwrap();
        assert_eq!(mime, "image/jpeg");
        assert_eq!(data, "QUJD");
        assert!(split_data_uri("https://x/y.png").is_none());
    }

    #[test]
    fn unknown_provider_lists_choices() {
        let e = match resolve("openai", "bogus") {
            Ok(_) => panic!("bogus 不该解析成功"),
            Err(e) => e.to_string(),
        };
        assert!(e.contains("chat / responses / anthropic / gemini"), "{e}");
    }

    #[test]
    fn reasoning_models_prefer_responses_on_openai_family() {
        assert_eq!(
            model_preferred_protocol("openai", "gpt-5"),
            Some("responses")
        );
        assert_eq!(model_preferred_protocol("", "o3-mini"), Some("responses"));
        assert_eq!(
            model_preferred_protocol("openrouter", "openai/gpt-6"),
            Some("responses")
        );
        assert_eq!(model_preferred_protocol("openai", "gpt-4o"), None);
        // 别家供应商重名的模型不做推断
        assert_eq!(model_preferred_protocol("deepseek", "o1-preview"), None);
        assert_eq!(model_preferred_protocol("anthropic", "claude-o3"), None);
    }

    #[test]
    fn protocol_chain_adds_fallbacks_deduped_and_automatic_chat() {
        let fb = vec!["chat".to_string(), "bogus".to_string()];
        assert_eq!(
            protocols_for("my-vendor", "responses", &fb, "m1"),
            vec!["responses", "chat"]
        );
        // 已有 chat 就不再重复追加
        assert_eq!(
            protocols_for("my-vendor", "responses", &["chat".into()], "m1"),
            vec!["responses", "chat"]
        );
        // 显式主协议优先于模型推断
        assert_eq!(protocols_for("openai", "chat", &[], "gpt-5"), vec!["chat"]);
        // 留空主协议时按 model 推断
        assert_eq!(
            protocols_for("openai", "", &[], "gpt-5"),
            vec!["responses", "chat"]
        );
        // 非 OpenAI 系不自动补 chat
        assert_eq!(
            protocols_for("anthropic", "", &[], "claude-sonnet-4"),
            vec!["anthropic"]
        );
    }

    #[test]
    fn resolve_chain_always_returns_at_least_one_provider() {
        let chain = resolve_chain("my-vendor", "responses", &["bogus".into()], "m");
        let names: Vec<&str> = chain.iter().map(|p| p.name()).collect();
        assert_eq!(names, vec!["responses", "chat"]);
    }
    #[test]
    fn xfyun_is_recognized_and_needs_max_completion_tokens() {
        assert!(known_vendor("xfyun"));
        assert!(known_vendor("Spark"));
        assert!(is_xfyun("iflytek"));
        assert_eq!(vendor_default_protocol("xfyun"), "chat");
        assert!(needs_max_completion_tokens("xfyun"));
        assert!(!needs_max_completion_tokens("deepseek"));
        assert_eq!(thinking_style("xfyun", "任意新型号"), Some("thinking_type"));
        assert!(!supports_temperature(
            "xfyun",
            "任意新型号",
            Some(Reasoning::High)
        ));
    }

    #[test]
    fn reasoning_parsing_covers_levels_budgets_and_typos() {
        assert_eq!(parse_reasoning("").unwrap(), None);
        assert_eq!(parse_reasoning("  ").unwrap(), None);
        assert_eq!(parse_reasoning("off").unwrap(), Some(Reasoning::Off));
        assert_eq!(parse_reasoning("LOW").unwrap(), Some(Reasoning::Low));
        assert_eq!(parse_reasoning("medium").unwrap(), Some(Reasoning::Medium));
        assert_eq!(parse_reasoning("high").unwrap(), Some(Reasoning::High));
        assert_eq!(
            parse_reasoning("2048").unwrap(),
            Some(Reasoning::Budget(2048))
        );
        assert_eq!(
            parse_reasoning("999999").unwrap(),
            Some(Reasoning::Budget(100_000)),
            "超上限按 10 万封顶"
        );
        assert!(parse_reasoning("thinking").is_err());
    }

    #[test]
    fn effort_and_budget_projections_are_consistent() {
        assert_eq!(Reasoning::Off.budget_tokens(), 0);
        assert_eq!(Reasoning::Low.budget_tokens(), 1024);
        assert_eq!(Reasoning::Budget(777).effort(), "max");
        assert_eq!(Reasoning::Off.effort(), "none");
        assert_eq!(Reasoning::Minimal.budget_tokens(), 512);
        assert_eq!(Reasoning::XHigh.effort(), "xhigh");
        assert_eq!(Reasoning::Adaptive.budget_tokens(), 0);
    }

    #[test]
    fn effort_values_are_per_protocol_and_validated() {
        // chat 是供应商无关的宽松集合，收窄靠 wire_effort 的重映射
        assert!(effort_values("chat").contains(&"xhigh"));
        assert!(!effort_values("chat").contains(&"adaptive"));
        assert!(
            !effort_values("responses").contains(&"xhigh"),
            "OpenAI/星火都只到 high"
        );
        assert!(effort_values("anthropic").contains(&"adaptive"));
        assert!(check_reasoning("chat", "", Reasoning::High).is_none());
        let bad = check_reasoning("anthropic", "", Reasoning::XHigh).unwrap();
        assert!(bad.contains("不接受档位 xhigh"), "{bad}");
        // adaptive 的 wire 是 high，但配置词必须按协议校验
        assert!(check_reasoning("chat", "", Reasoning::Adaptive).is_some());
        assert!(check_reasoning("anthropic", "", Reasoning::Adaptive).is_none());
        // 预算数字任何协议都收
        assert!(check_reasoning("anthropic", "", Reasoning::Budget(2048)).is_none());
    }

    #[test]
    fn vendor_specific_wire_effort_and_temperature_rules() {
        assert_eq!(
            wire_effort("dashscope", Reasoning::Minimal),
            Some("minimum")
        );
        assert_eq!(wire_effort("deepseek", Reasoning::Minimal), Some("low"));
        assert_eq!(wire_effort("openai", Reasoning::Minimal), Some("minimal"));
        assert_eq!(wire_effort("openai", Reasoning::Off), None);

        assert_eq!(
            thinking_style("dashscope", "qwen3.6-max"),
            Some("enable_thinking")
        );
        assert_eq!(
            thinking_style("moonshot", "kimi-k2.6"),
            Some("thinking_type")
        );
        assert_eq!(thinking_style("zhipu", "glm-5-air"), Some("thinking_type"));
        assert_eq!(thinking_style("openai", "gpt-5.1"), None);
        assert!(native_only_reasoning("moonshot", "kimi-k2.6"));
        assert!(!native_only_reasoning("dashscope", "qwen3.6-max"));

        assert!(!supports_temperature(
            "openai",
            "gpt-5.1",
            Some(Reasoning::High)
        ));
        assert!(!supports_temperature("openai", "o3-mini", None));
        assert!(supports_temperature(
            "openai",
            "gpt-6",
            Some(Reasoning::Off)
        ));
        assert!(!supports_temperature(
            "openai",
            "gpt-6",
            Some(Reasoning::High)
        ));
        assert!(supports_temperature(
            "deepseek",
            "deepseek-chat",
            Some(Reasoning::High)
        ));
    }

    #[test]
    fn claude_versions_split_adaptive_and_disable() {
        assert_eq!(claude_version("claude-opus-4-7"), Some((4, 7)));
        assert_eq!(claude_version("claude-sonnet-5"), Some((5, 0)));
        assert_eq!(claude_version("gpt-5"), None);
        assert!(claude_adaptive_only("claude-opus-4-7"));
        assert!(!claude_adaptive_only("claude-opus-4-6"));
        assert!(claude_adaptive_only("claude-sonnet-5-0"));
        assert!(claude_thinking_disable_supported("claude-opus-5-0"));
        assert!(!claude_thinking_disable_supported("claude-sonnet-4-6"));
        assert!(claude_sampling_deprecated("claude-mythos-preview"));
    }
}
