//! OpenAI 兼容族（OpenAI 官方 / DeepSeek / Moonshot / 智谱 / 通义 / OpenRouter /
//! Ollama / vLLM / LM Studio / xAI / Groq / 硅基流动 …）。
//!
//! 这一族的好处是：请求与响应都已经是内部形态，无需翻译——只拼 URL 与鉴权。

use serde_json::{Value, json};

use crate::config::LlmCfg;
use crate::error::{AppError, AppResult};
use crate::llm::client::ChatResp;

use super::{Caps, ChannelRequest, Prepared, Provider};

pub struct OpenAi;

impl Provider for OpenAi {
    fn name(&self) -> &'static str {
        "chat"
    }

    fn caps(&self) -> Caps {
        Caps {
            images: true,
            json_mode: true,
            tools: true,
            reasoning: true,
        }
    }

    fn prepare(&self, cfg: &LlmCfg, req: &ChannelRequest) -> AppResult<Prepared> {
        if cfg.api_base.trim().is_empty() {
            return Err(AppError::ParamError(
                "[llm].api_base 为空（openai 兼容族必须显式给网关地址，如 https://api.deepseek.com/v1）"
                    .into(),
            ));
        }
        let mut body = json!({
            "model": req.model,
            "messages": req.messages,
            "max_tokens": req.max_tokens,
            "temperature": req.temperature,
        });
        if req.json_mode {
            body["response_format"] = json!({"type": "json_object"});
        }
        if !req.tools.is_empty() {
            body["tools"] = Value::Array(req.tools.clone());
            body["tool_choice"] = json!("auto");
        }
        if let Some(r) = req.reasoning {
            // OpenAI 系推理模型（o 系 / gpt-5）不接受自定义温度
            body["reasoning_effort"] = json!(r.effort());
            if let Some(obj) = body.as_object_mut() {
                obj.remove("temperature");
            }
        }
        Ok(Prepared {
            url: format!("{}/chat/completions", cfg.api_base.trim_end_matches('/')),
            headers: vec![
                ("Authorization".into(), format!("Bearer {}", cfg.api_key)),
                ("Content-Type".into(), "application/json".into()),
            ],
            body,
        })
    }

    fn parse(&self, raw: &str) -> AppResult<ChatResp> {
        serde_json::from_str(raw)
            .map_err(|e| AppError::LlmBadResponse(format!("响应解析失败：{e}")))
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
        let p = OpenAi.prepare(&cfg(), &req(vec![], false)).unwrap();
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
        let p = OpenAi.prepare(&cfg(), &req(tools, true)).unwrap();
        assert_eq!(p.body["response_format"]["type"], "json_object");
        assert_eq!(p.body["tools"][0]["function"]["name"], "shell");
        assert_eq!(p.body["tool_choice"], "auto");
    }

    #[test]
    fn empty_api_base_is_a_config_error() {
        let mut c = cfg();
        c.api_base.clear();
        let e = OpenAi
            .prepare(&c, &req(vec![], false))
            .unwrap_err()
            .to_string();
        assert!(e.contains("api_base"), "{e}");
    }

    #[test]
    fn response_is_parsed_into_canonical_shape() {
        let raw = r#"{"choices":[{"message":{"content":"ok","tool_calls":null},"finish_reason":"stop"}],"usage":{"prompt_tokens":3,"completion_tokens":2}}"#;
        let r = OpenAi.parse(raw).unwrap();
        assert_eq!(r.choices[0].message.content, "ok");
        assert_eq!(r.usage.unwrap().prompt_tokens, 3);
    }
    #[test]
    fn reasoning_effort_is_sent_and_temperature_dropped() {
        let mut r = req(Vec::new(), false);
        r.reasoning = Some(Reasoning::Medium);
        let body = OpenAi.prepare(&cfg(), &r).unwrap().body;
        assert_eq!(body["reasoning_effort"], json!("medium"));
        assert!(
            body.get("temperature").is_none(),
            "推理模型不接受自定义温度"
        );
    }

    #[test]
    fn no_reasoning_keeps_temperature() {
        let body = OpenAi
            .prepare(&cfg(), &req(Vec::new(), false))
            .unwrap()
            .body;
        assert!(body.get("reasoning_effort").is_none());
        let t = body["temperature"].as_f64().unwrap();
        assert!((t - 0.3).abs() < 1e-6, "temperature 保持原值：{t}");
    }
}
