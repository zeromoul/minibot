//! OpenAI 兼容族（OpenAI 官方 / DeepSeek / Moonshot / 智谱 / 通义 / OpenRouter /
//! Ollama / vLLM / LM Studio / xAI / Groq / 硅基流动 …）。
//!
//! 这一族的好处是：请求与响应都已经是内部形态，无需翻译——只拼 URL 与鉴权。

use serde_json::{Value, json};

use crate::config::LlmCfg;
use crate::error::{AppError, AppResult};
use crate::llm::client::ChatResp;

use super::{
    Caps, ChannelRequest, Prepared, Provider, native_only_reasoning, needs_max_completion_tokens,
    supports_temperature, thinking_style, wire_effort,
};

/// 通用 chat 协议的供应商能力位（怪癖开关）。默认全开（OpenAI 官方/DeepSeek 等）；
/// 有专属行为的供应商在自己的文件里（见 `xfyun.rs`）声明一份常量交给这里。
#[derive(Clone, Copy)]
pub(crate) struct ChatQuirks {
    /// 端点默认地址（`[llm].api_base` 为空时用它；None = 必须显式给网关）
    pub base: Option<&'static str>,
    /// 是否接受 `temperature`
    pub temperature: bool,
    /// 是否接受 `response_format`
    pub json_mode: bool,
    /// 是否接受图片分片
    pub images: bool,
    /// 是否用 HTTP 200 + 顶层 `code` 表达业务错误
    pub business_code: bool,
    /// 是否必须用 `max_completion_tokens`（None 时按供应商契约判断）
    pub max_completion_tokens: Option<bool>,
    /// 原生思考开关形态（None 时按供应商 + 模型规则判断）
    pub thinking: Option<&'static str>,
}

/// 「无怪癖」供应商的默认能力位（OpenAI 官方 / DeepSeek / Moonshot / 通义 …）。
pub(crate) const GENERIC: ChatQuirks = ChatQuirks {
    base: None,
    temperature: true,
    json_mode: true,
    images: true,
    business_code: false,
    max_completion_tokens: None,
    thinking: None,
};

pub struct OpenAi {
    quirks: ChatQuirks,
}

impl OpenAi {
    pub(crate) fn new(quirks: ChatQuirks) -> Self {
        Self { quirks }
    }
}

impl Default for OpenAi {
    fn default() -> Self {
        Self::new(GENERIC)
    }
}

impl Provider for OpenAi {
    fn name(&self) -> &'static str {
        "chat"
    }

    fn caps(&self) -> Caps {
        Caps {
            images: self.quirks.images,
            json_mode: self.quirks.json_mode,
            tools: true,
            reasoning: true,
        }
    }

    fn default_base(&self) -> Option<&'static str> {
        self.quirks.base
    }

    fn prepare(&self, cfg: &LlmCfg, req: &ChannelRequest) -> AppResult<Prepared> {
        let base = if cfg.api_base.trim().is_empty() {
            match self.default_base() {
                Some(b) => b.to_string(),
                None => {
                    return Err(AppError::ParamError(
                        "[llm].api_base 为空（openai 兼容族必须显式给网关地址，如 https://api.deepseek.com/v1）"
                            .into(),
                    ));
                }
            }
        } else {
            cfg.api_base.trim_end_matches('/').to_string()
        };
        let mut body = json!({
            "model": req.model,
            "messages": req.messages,
        });
        // 预算字段名：配置优先 → 供应商型号无关契约 → 默认 max_tokens。
        // 不列举具体型号：星火以后加/下架模型都不用改代码。
        let token_field = if cfg.token_field.trim().is_empty() {
            let vendor_says = self
                .quirks
                .max_completion_tokens
                .unwrap_or_else(|| needs_max_completion_tokens(&cfg.provider));
            if vendor_says {
                "max_completion_tokens"
            } else {
                "max_tokens"
            }
        } else {
            cfg.token_field.trim()
        };
        // max_tokens = 0（默认）= 不发预算字段，输出上限交给模型自身最大预算
        if req.max_tokens > 0 {
            body[token_field] = json!(req.max_tokens);
        }
        let send_temp = if cfg.temperature_policy.eq_ignore_ascii_case("off") {
            false
        } else if cfg.temperature_policy.eq_ignore_ascii_case("on") {
            true
        } else {
            self.quirks.temperature
                && supports_temperature(&cfg.provider, &req.model, req.reasoning)
        };
        if send_temp {
            body["temperature"] = json!(req.temperature);
        }
        if req.json_mode && self.quirks.json_mode {
            body["response_format"] = json!({"type": "json_object"});
        }
        if !req.tools.is_empty() {
            body["tools"] = Value::Array(req.tools.clone());
            body["tool_choice"] = json!("auto");
        }
        if let Some(r) = req.reasoning {
            // 原生开关形态：配置优先 → 供应商能力位 → 供应商/模型规则
            let style = if cfg.thinking.trim().is_empty() {
                self.quirks
                    .thinking
                    .or_else(|| thinking_style(&cfg.provider, &req.model))
            } else {
                Some(cfg.thinking.trim())
            };
            match style {
                Some("enable_thinking") => body["enable_thinking"] = json!(r.is_on()),
                Some("thinking_type") => {
                    let kind = if r.is_on() { "enabled" } else { "disabled" };
                    body["thinking"] = json!({"type": kind});
                }
                Some("none") => {}
                _ => {}
            }
            // 原生开关与 reasoning_effort 同时发会被拒（Kimi/星火如此），二选一
            if !native_only_reasoning(&cfg.provider, &req.model)
                && Some(style) != Some(Some("none"))
                && let Some(word) = wire_effort(&cfg.provider, r)
            {
                body["reasoning_effort"] = json!(word);
            }
        }
        Ok(Prepared {
            url: format!("{base}/chat/completions"),
            headers: vec![
                ("Authorization".into(), format!("Bearer {}", cfg.api_key)),
                ("Content-Type".into(), "application/json".into()),
            ],
            body,
        })
    }

    fn parse(&self, raw: &str) -> AppResult<ChatResp> {
        let v: Value = serde_json::from_str(raw)
            .map_err(|e| AppError::LlmBadResponse(format!("响应解析失败：{e}")))?;
        // 部分网关（讯飞星火）用 HTTP 200 + 顶层 code 表达业务错误
        if self.quirks.business_code
            && let Some(code) = v.get("code").and_then(Value::as_i64)
            && code != 0
        {
            let msg = v
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("未知错误");
            return Err(AppError::LlmHttp(format!("业务错误 {code}：{msg}")));
        }
        serde_json::from_value(v)
            .map_err(|e| AppError::LlmBadResponse(format!("响应字段缺失：{e}")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::provider::{ChannelRequest, Provider, Reasoning};

    fn cfg() -> LlmCfg {
        LlmCfg {
            api_base: "https://api.deepseek.com/v1/".into(),
            api_key: "sk-test".into(),
            ..LlmCfg::default()
        }
    }

    fn req(tools: Vec<Value>, json_mode: bool) -> ChannelRequest {
        ChannelRequest {
            model: "deepseek-chat".into(),
            messages: vec![json!({"role": "user", "content": "hi"})],
            max_tokens: 64,
            temperature: 0.3,
            json_mode,
            tools,
            reasoning: None,
        }
    }

    #[test]
    fn url_and_auth_follow_openai_convention() {
        let p = OpenAi::default()
            .prepare(&cfg(), &req(vec![], false))
            .unwrap();
        assert_eq!(p.url, "https://api.deepseek.com/v1/chat/completions");
        assert!(
            p.headers
                .iter()
                .any(|(k, v)| k == "Authorization" && v == "Bearer sk-test")
        );
        assert_eq!(p.body["model"], "deepseek-chat");
        assert!(p.body.get("response_format").is_none());
        assert!(p.body.get("tools").is_none());
    }

    #[test]
    fn json_mode_and_tools_are_passed_through() {
        let tools = vec![
            json!({"type":"function","function":{"name":"shell","description":"d","parameters":{"type":"object"}}}),
        ];
        let p = OpenAi::default()
            .prepare(&cfg(), &req(tools, true))
            .unwrap();
        assert_eq!(p.body["response_format"]["type"], "json_object");
        assert_eq!(p.body["tools"][0]["function"]["name"], "shell");
        assert_eq!(p.body["tool_choice"], "auto");
    }

    #[test]
    fn empty_api_base_is_a_config_error() {
        let mut c = cfg();
        c.api_base.clear();
        let e = OpenAi::default()
            .prepare(&c, &req(vec![], false))
            .unwrap_err()
            .to_string();
        assert!(e.contains("api_base"), "{e}");
    }

    #[test]
    fn response_is_parsed_into_canonical_shape() {
        let raw = r#"{"choices":[{"message":{"content":"ok","tool_calls":null},"finish_reason":"stop"}],"usage":{"prompt_tokens":3,"completion_tokens":2}}"#;
        let r = OpenAi::default().parse(raw).unwrap();
        assert_eq!(r.choices[0].message.content, "ok");
        assert_eq!(r.usage.unwrap().prompt_tokens, 3);
    }
    #[test]
    fn config_escape_hatches_override_vendor_contract() {
        // 供应商改了契约或加了新型号时，靠配置纠偏，不用改代码
        let mut cfg = cfg();
        cfg.token_field = "max_tokens".into();
        cfg.thinking = "none".into();
        cfg.temperature_policy = "on".into();
        let mut r = req(Vec::new(), false);
        r.reasoning = Some(Reasoning::High);
        let b = OpenAi::new(crate::llm::provider::xfyun::CHAT)
            .prepare(&cfg, &r)
            .unwrap()
            .body;
        assert_eq!(b["max_tokens"], json!(64));
        assert!(b.get("max_completion_tokens").is_none());
        assert!(
            b.get("thinking").is_none(),
            "thinking=none 表示不发原生开关"
        );
        assert!(b.get("reasoning_effort").is_none());
        let t = b["temperature"].as_f64().unwrap();
        assert!((t - 0.3).abs() < 1e-6, "on 强制发送：{t}");
    }

    #[test]
    fn reasoning_effort_is_sent_and_non_reasoning_model_keeps_temperature() {
        let mut r = req(Vec::new(), false);
        r.reasoning = Some(Reasoning::Medium);
        let body = OpenAi::default().prepare(&cfg(), &r).unwrap().body;
        assert_eq!(body["reasoning_effort"], json!("medium"));
        let t = body["temperature"].as_f64().unwrap();
        assert!((t - 0.3).abs() < 1e-6, "deepseek 接受温度：{t}");
    }

    #[test]
    fn reasoning_model_drops_temperature() {
        let mut r = req(Vec::new(), false);
        r.model = "gpt-5.1".into();
        r.reasoning = Some(Reasoning::High);
        let body = OpenAi::default().prepare(&cfg(), &r).unwrap().body;
        assert_eq!(body["reasoning_effort"], json!("high"));
        assert!(body.get("temperature").is_none(), "gpt-5 不接受温度");
    }

    #[test]
    fn off_sends_no_effort_for_plain_models_but_native_disable_for_kimi() {
        let mut r = req(Vec::new(), false);
        r.reasoning = Some(Reasoning::Off);
        let body = OpenAi::default().prepare(&cfg(), &r).unwrap().body;
        assert!(body.get("reasoning_effort").is_none(), "off 不发 effort");

        let mut k = req(Vec::new(), false);
        k.model = "kimi-k2.6".into();
        k.reasoning = Some(Reasoning::High);
        let kb = OpenAi::default().prepare(&cfg(), &k).unwrap().body;
        assert_eq!(kb["thinking"]["type"], json!("enabled"));
        assert!(
            kb.get("reasoning_effort").is_none(),
            "Kimi 同时收两者会被拒"
        );
    }

    #[test]
    fn qwen_uses_enable_thinking_and_dashscope_minimal_alias() {
        let mut q = req(Vec::new(), false);
        q.model = "qwen3.6-max".into();
        q.reasoning = Some(Reasoning::Minimal);
        let body = OpenAi::default().prepare(&cfg(), &q).unwrap().body;
        assert_eq!(body["enable_thinking"], json!(true));
        assert_eq!(body["reasoning_effort"], json!("minimal"));

        let mut c = cfg();
        c.provider = "dashscope".into();
        let body2 = OpenAi::default().prepare(&c, &q).unwrap().body;
        assert_eq!(body2["reasoning_effort"], json!("minimum"));
    }

    #[test]
    fn no_reasoning_keeps_temperature() {
        let body = OpenAi::default()
            .prepare(&cfg(), &req(Vec::new(), false))
            .unwrap()
            .body;
        assert!(body.get("reasoning_effort").is_none());
        let t = body["temperature"].as_f64().unwrap();
        assert!((t - 0.3).abs() < 1e-6, "temperature 保持原值：{t}");
    }
}
