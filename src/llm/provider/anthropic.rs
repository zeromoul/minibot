//! Anthropic Claude（Messages API）。
//!
//! 与 OpenAI 形态的三处硬差异：
//! 1. system 提示是**顶层字段**，不出现在 messages 里；
//! 2. 内容一律是**分片数组**（text / image / tool_use / tool_result）；
//! 3. 工具结果不是 role=tool 消息，而是 user 消息里的 `tool_result` 分片，
//!    且工具定义用 `input_schema` 而不是 `parameters`。
//!
//! 因此本适配器做双向翻译：内部形态（OpenAI 风格）↔ Claude 形态。

use serde_json::{Value, json};

use crate::config::LlmCfg;
use crate::error::{AppError, AppResult};
use crate::llm::client::{ChatResp, Choice, Message, RawFnCall, RawToolCall, Usage};

use super::{
    Caps, ChannelRequest, Prepared, Provider, Reasoning, claude_adaptive_only,
    claude_sampling_deprecated, claude_thinking_disable_supported, content_text, map_finish_reason,
    split_data_uri, split_system, tool_parts,
};

/// Claude 官方默认地址（`api_base` 留空时回落）。
const DEFAULT_BASE: &str = "https://api.anthropic.com/v1";
/// `anthropic-version` 头缺省值；可用 `[llm].api_version` 覆盖。
const DEFAULT_VERSION: &str = "2023-06-01";

pub struct Anthropic;

impl Provider for Anthropic {
    fn name(&self) -> &'static str {
        "anthropic"
    }

    fn default_base(&self) -> Option<&'static str> {
        Some(DEFAULT_BASE)
    }

    fn caps(&self) -> Caps {
        Caps {
            images: true,
            // Messages API 没有 response_format：靠 system 指令兜底，能力位记 false
            json_mode: false,
            tools: true,
            reasoning: true,
        }
    }

    fn prepare(&self, cfg: &LlmCfg, req: &ChannelRequest) -> AppResult<Prepared> {
        let (mut system, rest) = split_system(&req.messages);
        if req.json_mode {
            let note = "只输出一个 JSON 对象，不要任何解释文字，也不要用 ```json 代码块包裹。";
            if system.is_empty() {
                system = note.to_string();
            } else {
                system.push_str("\n\n");
                system.push_str(note);
            }
        }
        let messages = to_claude_messages(&rest);
        if messages.is_empty() {
            return Err(AppError::ParamError(
                "anthropic 请求没有任何非 system 消息".into(),
            ));
        }
        // anthropic 必填 max_tokens；0（默认=模型最大预算的语义）折成安全默认 8192，
        // 思考开启时下方仍会抬到 budget + 4096
        let max_tokens = if req.max_tokens == 0 {
            8192
        } else {
            req.max_tokens
        };
        let mut body = json!({
            "model": req.model,
            "max_tokens": max_tokens,
            "temperature": req.temperature,
            "messages": messages,
        });
        if !system.is_empty() {
            body["system"] = json!(system);
        }
        if !req.tools.is_empty() {
            let tools: Vec<Value> = req
                .tools
                .iter()
                .filter_map(tool_parts)
                .map(|(name, description, input_schema)| {
                    json!({"name": name, "description": description, "input_schema": input_schema})
                })
                .collect();
            body["tools"] = Value::Array(tools);
            body["tool_choice"] = json!({"type": "auto"});
        }
        if let Some(r) = req.reasoning {
            let budget = r.budget_tokens();
            let adaptive_only = claude_adaptive_only(&req.model);
            if !r.is_on() && claude_thinking_disable_supported(&req.model) {
                // 新版本 Claude 默认就思考，不显式关等于没关
                body["thinking"] = json!({"type": "disabled"});
            } else if adaptive_only && r.is_on() {
                // 新模型删掉了手动预算：改成「让模型自己决定 + effort」
                body["thinking"] = json!({"type": "adaptive"});
                body["output_config"] = json!({"effort": r.effort()});
            } else if matches!(r, Reasoning::Adaptive) {
                // 老模型不认 adaptive，折成 medium 预算
                body["thinking"] = json!({"type": "enabled", "budget_tokens": 4096});
                body["max_tokens"] = json!(max_tokens.max(4096 + 4096));
                body["temperature"] = json!(1.0);
            } else if r.is_on() {
                // 开思考时 anthropic 要求 temperature = 1，且 max_tokens 必须大于 budget
                body["thinking"] = json!({"type": "enabled", "budget_tokens": budget});
                body["max_tokens"] = json!(max_tokens.max(budget + 4096));
                body["temperature"] = json!(1.0);
            }
            if adaptive_only || claude_sampling_deprecated(&req.model) {
                // 这些版本不许发 sampling 参数
                if let Some(obj) = body.as_object_mut() {
                    obj.remove("temperature");
                }
            }
        }
        let base = if cfg.api_base.trim().is_empty() {
            DEFAULT_BASE.to_string()
        } else {
            cfg.api_base.trim_end_matches('/').to_string()
        };
        let version = if cfg.api_version.trim().is_empty() {
            DEFAULT_VERSION.to_string()
        } else {
            cfg.api_version.trim().to_string()
        };
        Ok(Prepared {
            url: format!("{base}/messages"),
            headers: vec![
                ("x-api-key".into(), cfg.api_key.clone()),
                ("anthropic-version".into(), version),
                ("Content-Type".into(), "application/json".into()),
            ],
            body,
        })
    }

    fn parse(&self, raw: &str) -> AppResult<ChatResp> {
        let v: Value = serde_json::from_str(raw)
            .map_err(|e| AppError::LlmBadResponse(format!("Claude 响应解析失败：{e}")))?;
        if let Some(err) = v.get("error") {
            return Err(AppError::LlmHttp(format!(
                "Claude 返回错误：{}",
                err["message"].as_str().unwrap_or("unknown")
            )));
        }
        let mut text = String::new();
        let mut calls: Vec<RawToolCall> = Vec::new();
        if let Some(blocks) = v["content"].as_array() {
            for b in blocks {
                match b["type"].as_str().unwrap_or("") {
                    "text" => {
                        if let Some(t) = b["text"].as_str() {
                            text.push_str(t);
                        }
                    }
                    "tool_use" => calls.push(RawToolCall {
                        id: b["id"].as_str().map(|s| s.to_string()),
                        function: Some(RawFnCall {
                            name: b["name"].as_str().unwrap_or("").to_string(),
                            arguments: b["input"].to_string(),
                        }),
                    }),
                    _ => {}
                }
            }
        }
        let finish = map_finish_reason(v["stop_reason"].as_str().unwrap_or(""));
        let usage = v.get("usage").map(|u| Usage {
            prompt_tokens: u["input_tokens"].as_u64().unwrap_or(0),
            completion_tokens: u["output_tokens"].as_u64().unwrap_or(0),
        });
        Ok(ChatResp {
            choices: vec![Choice {
                message: Message {
                    content: text,
                    tool_calls: if calls.is_empty() { None } else { Some(calls) },
                    reasoning_content: None,
                },
                finish_reason: Some(finish),
            }],
            usage,
        })
    }
}

/// 内部 messages → Claude messages（分片数组 + 相邻同角色合并 + tool_result 归到 user）。
fn to_claude_messages(msgs: &[Value]) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::new();
    let mut push = |role: &str, blocks: Vec<Value>| {
        if blocks.is_empty() {
            return;
        }
        if let Some(last) = out.last_mut()
            && last["role"].as_str() == Some(role)
            && let Some(arr) = last["content"].as_array_mut()
        {
            arr.extend(blocks);
            return;
        }
        out.push(json!({"role": role, "content": blocks}));
    };
    for m in msgs {
        match m["role"].as_str().unwrap_or("user") {
            "assistant" => {
                let mut blocks = Vec::new();
                let text = content_text(&m["content"]);
                if !text.is_empty() {
                    blocks.push(json!({"type": "text", "text": text}));
                }
                if let Some(calls) = m["tool_calls"].as_array() {
                    for c in calls {
                        let name = c["function"]["name"].as_str().unwrap_or("");
                        let args = c["function"]["arguments"]
                            .as_str()
                            .and_then(|s| serde_json::from_str::<Value>(s).ok())
                            .unwrap_or_else(|| json!({}));
                        blocks.push(json!({
                            "type": "tool_use",
                            "id": c["id"].as_str().unwrap_or("call_0"),
                            "name": name,
                            "input": args,
                        }));
                    }
                }
                push("assistant", blocks);
            }
            "tool" => {
                let body = content_text(&m["content"]);
                push(
                    "user",
                    vec![json!({
                        "type": "tool_result",
                        "tool_use_id": m["tool_call_id"].as_str().unwrap_or("call_0"),
                        "content": body,
                    })],
                );
            }
            _ => {
                let mut blocks = Vec::new();
                if let Some(arr) = m["content"].as_array() {
                    for p in arr {
                        if p["type"].as_str() == Some("image_url") {
                            let uri = p["image_url"]["url"].as_str().unwrap_or("");
                            if let Some((mime, data)) = split_data_uri(uri) {
                                blocks.push(json!({
                                    "type": "image",
                                    "source": {"type": "base64", "media_type": mime, "data": data},
                                }));
                                continue;
                            }
                        }
                        let t = p["text"].as_str().unwrap_or("");
                        if !t.is_empty() {
                            blocks.push(json!({"type": "text", "text": t}));
                        }
                    }
                } else {
                    let t = content_text(&m["content"]);
                    if !t.is_empty() {
                        blocks.push(json!({"type": "text", "text": t}));
                    }
                }
                push("user", blocks);
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::provider::{Provider, Reasoning};

    fn cfg() -> LlmCfg {
        LlmCfg {
            provider: "anthropic".into(),
            api_key: "sk-ant".into(),
            ..LlmCfg::default()
        }
    }

    fn req(json_mode: bool, tools: Vec<Value>) -> ChannelRequest {
        ChannelRequest {
            model: "claude-sonnet-4-6".into(),
            messages: vec![
                json!({"role": "system", "content": "你是助手"}),
                json!({"role": "user", "content": "hi"}),
            ],
            max_tokens: 128,
            temperature: 0.2,
            json_mode,
            tools,
            reasoning: None,
        }
    }

    #[test]
    fn empty_api_base_falls_back_to_official_endpoint() {
        let p = Anthropic.prepare(&cfg(), &req(false, vec![])).unwrap();
        assert_eq!(p.url, "https://api.anthropic.com/v1/messages");
        assert!(
            p.headers
                .iter()
                .any(|(k, v)| k == "x-api-key" && v == "sk-ant")
        );
        assert!(
            p.headers
                .iter()
                .any(|(k, v)| k == "anthropic-version" && v == "2023-06-01")
        );
        assert_eq!(p.body["system"], "你是助手");
        assert_eq!(p.body["messages"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn json_mode_is_done_by_system_instruction() {
        let p = Anthropic.prepare(&cfg(), &req(true, vec![])).unwrap();
        let sys = p.body["system"].as_str().unwrap();
        assert!(sys.contains("只输出一个 JSON 对象"), "{sys}");
        assert!(p.body.get("response_format").is_none());
    }

    #[test]
    fn api_version_can_be_overridden() {
        let mut c = cfg();
        c.api_version = "2024-10-22".into();
        let p = Anthropic.prepare(&c, &req(false, vec![])).unwrap();
        assert!(
            p.headers
                .iter()
                .any(|(k, v)| k == "anthropic-version" && v == "2024-10-22")
        );
    }

    #[test]
    fn tools_use_input_schema_not_parameters() {
        let tools = vec![
            json!({"type":"function","function":{"name":"shell","description":"d","parameters":{"type":"object","properties":{"cmd":{"type":"string"}}}}}),
        ];
        let p = Anthropic.prepare(&cfg(), &req(false, tools)).unwrap();
        assert_eq!(p.body["tools"][0]["name"], "shell");
        assert_eq!(
            p.body["tools"][0]["input_schema"]["properties"]["cmd"]["type"],
            "string"
        );
        assert!(p.body["tools"][0].get("parameters").is_none());
        assert_eq!(p.body["tool_choice"]["type"], "auto");
    }

    #[test]
    fn tool_results_become_user_blocks_merged_together() {
        let msgs = vec![
            json!({"role": "user", "content": "跑两次"}),
            json!({"role": "assistant", "content": null, "tool_calls": [
                {"id": "a1", "type": "function", "function": {"name": "shell", "arguments": "{\"cmd\":\"ls\"}"}},
                {"id": "a2", "type": "function", "function": {"name": "shell", "arguments": "{\"cmd\":\"pwd\"}"}},
            ]}),
            json!({"role": "tool", "tool_call_id": "a1", "content": "a.txt"}),
            json!({"role": "tool", "tool_call_id": "a2", "content": "/home"}),
        ];
        let out = to_claude_messages(&msgs);
        assert_eq!(out.len(), 3, "user / assistant / 合并后的 user");
        assert_eq!(out[1]["content"][0]["type"], "tool_use");
        assert_eq!(out[1]["content"][0]["input"]["cmd"], "ls");
        assert_eq!(out[2]["content"].as_array().unwrap().len(), 2);
        assert_eq!(out[2]["content"][1]["tool_use_id"], "a2");
    }

    #[test]
    fn image_parts_become_base64_blocks() {
        let msgs = vec![json!({"role": "user", "content": [
            {"type": "text", "text": "看图"},
            {"type": "image_url", "image_url": {"url": "data:image/png;base64,QUJD"}},
        ]})];
        let out = to_claude_messages(&msgs);
        assert_eq!(out[0]["content"][1]["type"], "image");
        assert_eq!(out[0]["content"][1]["source"]["media_type"], "image/png");
        assert_eq!(out[0]["content"][1]["source"]["data"], "QUJD");
    }

    #[test]
    fn response_blocks_are_normalized() {
        let raw = r#"{"content":[{"type":"text","text":"好的"},{"type":"tool_use","id":"toolu_1","name":"shell","input":{"cmd":"ls"}}],"stop_reason":"tool_use","usage":{"input_tokens":11,"output_tokens":7}}"#;
        let r = Anthropic.parse(raw).unwrap();
        assert_eq!(r.choices[0].message.content, "好的");
        let calls = r.choices[0].message.tool_calls.as_ref().unwrap();
        assert_eq!(calls[0].id.as_deref(), Some("toolu_1"));
        assert_eq!(
            calls[0].function.as_ref().unwrap().arguments,
            "{\"cmd\":\"ls\"}"
        );
        assert_eq!(r.choices[0].finish_reason.as_deref(), Some("tool_calls"));
        let u = r.usage.unwrap();
        assert_eq!((u.prompt_tokens, u.completion_tokens), (11, 7));
    }

    #[test]
    fn error_payload_surfaces_as_http_error() {
        let raw = r#"{"type":"error","error":{"type":"invalid_request_error","message":"max_tokens 太小"}}"#;
        let e = Anthropic.parse(raw).unwrap_err().to_string();
        assert!(e.contains("max_tokens 太小"), "{e}");
    }
    #[test]
    fn thinking_budget_forces_temperature_one_and_room_for_tokens() {
        let mut r = req(false, Vec::new());
        r.max_tokens = 256;
        r.reasoning = Some(Reasoning::Medium);
        let body = Anthropic.prepare(&cfg(), &r).unwrap().body;
        assert_eq!(body["thinking"]["type"], json!("enabled"));
        assert_eq!(body["thinking"]["budget_tokens"], json!(4096));
        assert_eq!(body["temperature"], json!(1.0));
        assert_eq!(body["max_tokens"], json!(4096 + 4096));
    }

    #[test]
    fn numeric_budget_is_used_verbatim_and_off_disables_thinking() {
        let mut r = req(false, Vec::new());
        r.reasoning = Some(Reasoning::Budget(2048));
        let body = Anthropic.prepare(&cfg(), &r).unwrap().body;
        assert_eq!(body["thinking"]["budget_tokens"], json!(2048));

        let mut r2 = req(false, Vec::new());
        r2.reasoning = Some(Reasoning::Off);
        let body2 = Anthropic.prepare(&cfg(), &r2).unwrap().body;
        assert!(
            body2.get("thinking").is_none(),
            "老版本不主动发 disabled（默认就不思考）"
        );
        let t = body2["temperature"].as_f64().unwrap();
        assert!((t - 0.2).abs() < 1e-6, "关思考后温度回到原值：{t}");
    }

    #[test]
    fn new_claude_gets_explicit_disable_and_adaptive_thinking() {
        let mut off = req(false, Vec::new());
        off.model = "claude-opus-5-0".into();
        off.reasoning = Some(Reasoning::Off);
        let b = Anthropic.prepare(&cfg(), &off).unwrap().body;
        assert_eq!(b["thinking"]["type"], json!("disabled"));

        let mut on = req(false, Vec::new());
        on.model = "claude-opus-4-7".into();
        on.reasoning = Some(Reasoning::High);
        let b2 = Anthropic.prepare(&cfg(), &on).unwrap().body;
        assert_eq!(b2["thinking"]["type"], json!("adaptive"));
        assert_eq!(b2["output_config"]["effort"], json!("high"));
        assert!(b2.get("temperature").is_none(), "adaptive 版本不许发温度");
    }
}
