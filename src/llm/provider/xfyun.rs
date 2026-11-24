//! 讯飞星辰 MaaS（星火）：一个供应商、两套端点、六处专属怪癖。
//!
//! | 维度 | 星火实际要求 | 这里的处理 |
//! | --- | --- | --- |
//! | 端点 | chat 在 `/v2/chat/completions`，responses 在 `/v1/responses` | 两份 base 常量各自绑定 |
//! | `max_tokens` | 已废弃，只认 `max_completion_tokens` | 模型名 `spark-*` 命中即换键名（通用适配器按模型判断） |
//! | `temperature` | 只认固定值 1 | `temperature: false`——干脆不发 |
//! | 图片 | `content` 只支持 text 分片 | `images: false`——`client` 自动剥图 |
//! | `response_format` | chat 端点没有 | `json_mode: false`——改提示词约束 |
//! | 思考 | chat 走 `{"thinking":{"type":…}}`；responses 只认 `{"effort":…}` | 原生开关 + 无 `summary`/`include` |
//! | 错误 | HTTP 200 + 顶层 `code`（code=0 才成功） | `business_code: true`——解析前先查业务码 |
//!
//! 新增一家「有自己怪癖」的供应商，就照这个文件写：定义一份 `*Quirks` 常量 +
//! 一个实现 `Provider` 四方法的结构体，然后在 `mod.rs::for_protocol` 挂一行。

use crate::config::LlmCfg;
use crate::error::AppResult;
use crate::llm::client::ChatResp;

use super::openai::{ChatQuirks, OpenAi};
use super::responses::{Responses, ResponsesQuirks};
use super::{Caps, ChannelRequest, Prepared, Provider};

/// 星火 chat 前缀（responses 是 `/v1`，两家版本号不同）
pub(crate) const CHAT_BASE: &str = "https://maas-api.cn-huabei-1.xf-yun.com/v2";
/// 星火 responses 前缀
pub(crate) const RESPONSES_BASE: &str = "https://maas-api.cn-huabei-1.xf-yun.com/v1";

/// 星火在 chat 协议上的能力位。
pub(crate) const CHAT: ChatQuirks = ChatQuirks {
    base: Some(CHAT_BASE),
    temperature: false,
    json_mode: false,
    images: false,
    business_code: true,
    // 型号无关：星火整族都用这个键名，模型增删不用改代码
    max_completion_tokens: Some(true),
    thinking: Some("thinking_type"),
};

/// 星火在 responses 协议上的能力位。
pub(crate) const RESPONSES: ResponsesQuirks = ResponsesQuirks {
    base: Some(RESPONSES_BASE),
    images: false,
    plain_reasoning: true,
    business_code: true,
};

/// `provider = "xfyun"` + `protocol = "chat"`（缺省协议）。
pub struct XfyunChat {
    inner: OpenAi,
}

/// `provider = "xfyun"` + `protocol = "responses"`。
pub struct XfyunResponses {
    inner: Responses,
}

impl Default for XfyunChat {
    fn default() -> Self {
        Self {
            inner: OpenAi::new(CHAT),
        }
    }
}

impl Default for XfyunResponses {
    fn default() -> Self {
        Self {
            inner: Responses::new(RESPONSES),
        }
    }
}

impl Provider for XfyunChat {
    fn name(&self) -> &'static str {
        self.inner.name()
    }

    fn caps(&self) -> Caps {
        self.inner.caps()
    }

    fn default_base(&self) -> Option<&'static str> {
        self.inner.default_base()
    }

    fn prepare(&self, cfg: &LlmCfg, req: &ChannelRequest) -> AppResult<Prepared> {
        self.inner.prepare(cfg, req)
    }

    fn parse(&self, raw: &str) -> AppResult<ChatResp> {
        self.inner.parse(raw)
    }
}

impl Provider for XfyunResponses {
    fn name(&self) -> &'static str {
        self.inner.name()
    }

    fn caps(&self) -> Caps {
        self.inner.caps()
    }

    fn default_base(&self) -> Option<&'static str> {
        self.inner.default_base()
    }

    fn prepare(&self, cfg: &LlmCfg, req: &ChannelRequest) -> AppResult<Prepared> {
        self.inner.prepare(cfg, req)
    }

    fn parse(&self, raw: &str) -> AppResult<ChatResp> {
        self.inner.parse(raw)
    }
}

/// 星火是个「供应商 × 协议」的组合：同一份怪癖在两个协议上各有一个实现。
pub(crate) fn for_protocol(name: &str) -> Option<Box<dyn Provider>> {
    match name.trim().to_ascii_lowercase().as_str() {
        "" | "chat" | "openai" | "openai-chat" | "completions" | "chat-completions" => {
            Some(Box::new(XfyunChat::default()))
        }
        "responses" | "openai-responses" | "oai-responses" | "responses-api" => {
            Some(Box::new(XfyunResponses::default()))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::llm::provider::Reasoning;

    fn cfg() -> LlmCfg {
        LlmCfg {
            api_base: String::new(),
            api_key: "ak-test".into(),
            provider: "xfyun".into(),
            ..LlmCfg::default()
        }
    }

    fn req(json_mode: bool) -> ChannelRequest {
        ChannelRequest {
            model: "任意型号-2026a".into(),
            messages: vec![json!({"role": "user", "content": "hi"})],
            max_tokens: 64,
            temperature: 0.3,
            json_mode,
            tools: Vec::new(),
            reasoning: None,
        }
    }

    #[test]
    fn chat_drops_temperature_and_uses_max_completion_tokens() {
        let mut r = req(true);
        r.reasoning = Some(Reasoning::High);
        let p = XfyunChat::default().prepare(&cfg(), &r).unwrap();
        assert_eq!(p.url, format!("{CHAT_BASE}/chat/completions"));
        let b = &p.body;
        assert_eq!(b["max_completion_tokens"], json!(64), "星火只认这个键");
        assert!(b.get("max_tokens").is_none());
        assert!(b.get("temperature").is_none(), "温度固定 1，不该显式传");
        assert_eq!(b["thinking"]["type"], json!("enabled"), "思考走原生开关");
        assert!(
            b.get("reasoning_effort").is_none(),
            "星火不认 reasoning_effort"
        );
        assert!(
            b.get("response_format").is_none(),
            "chat 端点没有 response_format"
        );
    }

    #[test]
    fn arbitrary_model_names_still_get_vendor_rules() {
        // 控制台上架/下架型号不影响这里：规则按供应商，不按型号枚举
        for m in ["spark-x2.6", "任意新型号-2026a", "xfyun/whatever-v9"] {
            let mut r = req(true);
            r.model = m.into();
            r.reasoning = Some(Reasoning::High);
            let b = XfyunChat::default().prepare(&cfg(), &r).unwrap().body;
            assert_eq!(b["max_completion_tokens"], json!(64), "{m}");
            assert!(b.get("max_tokens").is_none(), "{m}");
            assert!(b.get("temperature").is_none(), "{m}");
            assert_eq!(b["thinking"]["type"], json!("enabled"), "{m}");
        }
    }

    #[test]
    fn caps_disable_images_and_json_mode() {
        let caps = XfyunChat::default().caps();
        assert!(!caps.images, "content 只支持 text 分片");
        assert!(!caps.json_mode);
    }

    #[test]
    fn chat_business_error_code_is_reported() {
        let raw = r#"{"code":10013,"message":"invalid api key","id":"x"}"#;
        let e = XfyunChat::default().parse(raw).unwrap_err().to_string();
        assert!(e.contains("10013") && e.contains("invalid api key"), "{e}");
    }

    #[test]
    fn responses_defaults_to_its_own_base_and_plain_reasoning() {
        let mut r = req(false);
        r.reasoning = Some(Reasoning::Medium);
        let p = XfyunResponses::default().prepare(&cfg(), &r).unwrap();
        assert_eq!(p.url, format!("{RESPONSES_BASE}/responses"));
        let b = &p.body;
        assert_eq!(b["reasoning"]["effort"], json!("medium"));
        assert!(b["reasoning"].get("summary").is_none(), "星火没有 summary");
        assert!(b.get("include").is_none(), "星火不支持 encrypted_content");
        assert!(!XfyunResponses::default().caps().images);
    }

    #[test]
    fn responses_business_error_code_is_reported() {
        let raw = r#"{"code":10013,"message":"quota exceeded"}"#;
        let e = XfyunResponses::default()
            .parse(raw)
            .unwrap_err()
            .to_string();
        assert!(e.contains("10013"), "{e}");
    }

    #[test]
    fn chat_base_and_responses_base_differ_in_version() {
        assert!(CHAT_BASE.ends_with("/v2"));
        assert!(RESPONSES_BASE.ends_with("/v1"));
        assert_ne!(CHAT_BASE, RESPONSES_BASE);
    }

    #[test]
    fn for_protocol_covers_both_and_rejects_others() {
        assert_eq!(for_protocol("chat").map(|p| p.name()), Some("chat"));
        assert_eq!(
            for_protocol("responses").map(|p| p.name()),
            Some("responses")
        );
        assert!(for_protocol("anthropic").is_none(), "星火只有这两套协议");
    }
}
