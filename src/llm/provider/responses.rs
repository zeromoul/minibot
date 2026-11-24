//! OpenAI **Responses API**（`POST {api_base}/responses`）——官方新一代协议，
//! 与 `chat/completions` 的差别集中在三处：
//!
//! | 维度 | chat/completions | responses |
//! | --- | --- | --- |
//! | 系统提示 | `messages` 里的 `system` | 顶层 `instructions` |
//! | 对话历史 | `messages`（role 序列） | `input`（条目数组，混排 message / function_call / function_call_output） |
//! | 工具结果 | role=tool 的消息 | `{type:"function_call_output", call_id, output}` |
//! | 输出 | `choices[0].message` | `output` 数组（message 分片 + function_call 条目） |
//!
//! 支持 `gpt-5` 系列等只能在 Responses API 上使用的模型；`[llm].provider = "responses"`
//! （别名 `openai-responses` / `oai-responses`）。
//!
//! 注意：`temperature` 不发送——OpenAI 的推理模型（gpt-5 / o3 系）会以 400 拒绝该参数，
//! 非推理模型缺省 temperature 也是 1.0，代价可忽略。

use serde_json::{Value, json};

use crate::config::LlmCfg;
use crate::error::{AppError, AppResult};
use crate::llm::client::{ChatResp, Choice, Message, RawFnCall, RawToolCall, Usage};

use super::{
    Caps, ChannelRequest, Prepared, Provider, content_text, map_finish_reason, split_system,
    tool_parts,
};

pub struct Responses {
    /// 供应商名（同一套 responses 协议下的差异：讯飞星火的 base 与 reasoning 形态）
    vendor: String,
}

impl Responses {
    pub fn new(vendor: &str) -> Self {
        Self {
            vendor: vendor.to_string(),
        }
    }
    fn xfyun(&self) -> bool {
        super::is_xfyun(&self.vendor)
    }
}

impl Default for Responses {
    fn default() -> Self {
        Self::new("")
    }
}

impl Provider for Responses {
    fn name(&self) -> &'static str {
        "responses"
    }

    fn caps(&self) -> Caps {
        let xf = self.xfyun();
        Caps {
            images: !xf,
            json_mode: true,
            tools: true,
            reasoning: true,
        }
    }

    fn default_base(&self) -> Option<&'static str> {
        if self.xfyun() {
            // 讯飞星火 MaaS：responses 在 /v1（chat 在 /v2）
            return Some("https://maas-api.cn-huabei-1.xf-yun.com/v1");
        }
        Some("https://api.openai.com/v1")
    }

    fn prepare(&self, cfg: &LlmCfg, req: &ChannelRequest) -> AppResult<Prepared> {
        let base = if cfg.api_base.trim().is_empty() {
            self.default_base().unwrap_or_default()
        } else {
            cfg.api_base.trim_end_matches('/')
        };
        let (sys, rest) = split_system(&req.messages);
        let mut body = json!({
            "model": req.model,
            "input": to_input(&rest),
            "max_output_tokens": req.max_tokens,
        });
        if !sys.is_empty() {
            body["instructions"] = json!(sys);
        }
        if req.json_mode {
            // Responses API 的 JSON 约束在 text.format 上，语义与 chat 的 response_format 等价
            body["text"] = json!({"format": {"type": "json_object"}});
        }
        if !req.tools.is_empty() {
            let tools: Vec<Value> = req
                .tools
                .iter()
                .filter_map(tool_parts)
                .map(|(name, desc, params)| {
                    json!({"type": "function", "name": name, "description": desc, "parameters": params})
                })
                .collect();
            body["tools"] = Value::Array(tools);
            body["tool_choice"] = json!("auto");
        }
        if let Some(r) = req.reasoning {
            // 只有推理模型认这个字段；给了就等于要求上游思考，非推理模型会 400
            if self.xfyun() {
                // 星火：reasoning 只认 effort（none/low/medium/high/max），无 summary/include
                body["reasoning"] = json!({"effort": r.effort()});
            } else {
                body["reasoning"] = json!({"effort": r.effort(), "summary": "auto"});
                // 下一轮要用思考内容回放时，需要显式声明加密内容回传
                body["include"] = json!(["reasoning.encrypted_content"]);
            }
        }
        Ok(Prepared {
            url: format!("{base}/responses"),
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
        if let Some(err) = v.get("error") {
            let msg = err["message"]
                .as_str()
                .filter(|s| !s.is_empty())
                .unwrap_or("未知错误");
            return Err(AppError::LlmHttp(format!("responses API 错误：{msg}")));
        }

        let mut content = String::new();
        let mut calls: Vec<RawToolCall> = Vec::new();
        if let Some(items) = v["output"].as_array() {
            for it in items {
                match it["type"].as_str() {
                    Some("message") => {
                        if let Some(parts) = it["content"].as_array() {
                            for p in parts {
                                // output_text / text 都见过，按 text 字段取
                                if let Some(t) = p["text"].as_str()
                                    && !t.is_empty()
                                {
                                    if !content.is_empty() {
                                        content.push('\n');
                                    }
                                    content.push_str(t);
                                }
                            }
                        }
                    }
                    Some("function_call") => calls.push(RawToolCall {
                        // 回合内用 call_id 与 function_call_output 配对；兼容只给 id 的实现
                        id: it["call_id"]
                            .as_str()
                            .or_else(|| it["id"].as_str())
                            .map(|s| s.to_string()),
                        function: Some(RawFnCall {
                            name: it["name"].as_str().unwrap_or_default().to_string(),
                            arguments: it["arguments"]
                                .as_str()
                                .filter(|s| !s.is_empty())
                                .unwrap_or("{}")
                                .to_string(),
                        }),
                    }),
                    _ => {}
                }
            }
        }

        let finish = if !calls.is_empty() {
            "tool_calls".to_string()
        } else if v["status"].as_str() == Some("incomplete") {
            match v["incomplete_details"]["reason"].as_str().unwrap_or("") {
                "max_output_tokens" => "length".to_string(),
                other => map_finish_reason(other),
            }
        } else {
            map_finish_reason(v["status"].as_str().unwrap_or(""))
        };

        let usage = v["usage"].as_object().map(|u| Usage {
            prompt_tokens: u.get("input_tokens").and_then(|x| x.as_u64()).unwrap_or(0),
            completion_tokens: u.get("output_tokens").and_then(|x| x.as_u64()).unwrap_or(0),
        });

        Ok(ChatResp {
            choices: vec![Choice {
                message: Message {
                    content,
                    tool_calls: if calls.is_empty() { None } else { Some(calls) },
                },
                finish_reason: Some(finish),
            }],
            usage,
        })
    }
}

/// 内部 messages → Responses 的 `input` 条目数组。
///
/// - assistant 的 `tool_calls` 变成独立的 `function_call` 条目（Responses 不再把它们
///   塞进消息体内）；`call_id` 必须与后面的 `function_call_output` 一致。
/// - role=tool 变成 `function_call_output`。
/// - user 含图片时发分片（`input_text` / `input_image`），否则发纯字符串。
fn to_input(messages: &[Value]) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::with_capacity(messages.len());
    for m in messages {
        match m["role"].as_str().unwrap_or("user") {
            "tool" => {
                let call_id = m["tool_call_id"].as_str().unwrap_or_default();
                out.push(json!({
                    "type": "function_call_output",
                    "call_id": call_id,
                    "output": content_text(&m["content"]),
                }));
            }
            "assistant" => {
                let text = content_text(&m["content"]);
                if !text.is_empty() {
                    out.push(json!({"role": "assistant", "content": text}));
                }
                if let Some(calls) = m["tool_calls"].as_array() {
                    for c in calls {
                        out.push(json!({
                            "type": "function_call",
                            "call_id": c["id"].as_str().unwrap_or_default(),
                            "name": c["function"]["name"].as_str().unwrap_or_default(),
                            "arguments": c["function"]["arguments"]
                                .as_str()
                                .filter(|s| !s.is_empty())
                                .unwrap_or("{}"),
                        }));
                    }
                }
            }
            role => {
                let parts: Option<Vec<Value>> = m["content"].as_array().map(|arr| {
                    arr.iter()
                        .filter_map(|p| {
                            if p["type"].as_str() == Some("image_url") {
                                p["image_url"]["url"]
                                    .as_str()
                                    .map(|u| json!({"type": "input_image", "image_url": u}))
                            } else {
                                p["text"]
                                    .as_str()
                                    .map(|t| json!({"type": "input_text", "text": t}))
                            }
                        })
                        .collect()
                });
                match parts {
                    Some(parts) => out.push(json!({"role": role, "content": parts})),
                    None => out.push(json!({"role": role, "content": content_text(&m["content"])})),
                }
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
            provider: "responses".into(),
            api_base: String::new(),
            api_key: "sk-test".into(),
            model: "gpt-5".into(),
            ..LlmCfg::default()
        }
    }

    fn req(messages: Vec<Value>) -> ChannelRequest {
        ChannelRequest {
            model: "gpt-5".into(),
            messages,
            max_tokens: 512,
            temperature: 0.7,
            json_mode: false,
            tools: Vec::new(),
            reasoning: None,
        }
    }

    #[test]
    fn empty_base_falls_back_to_official_endpoint() {
        let p = Responses::default()
            .prepare(&cfg(), &req(vec![json!({"role":"user","content":"hi"})]))
            .unwrap();
        assert_eq!(p.url, "https://api.openai.com/v1/responses");
        assert!(
            p.headers
                .iter()
                .any(|(k, v)| k == "Authorization" && v == "Bearer sk-test")
        );
    }

    #[test]
    fn system_becomes_instructions_and_is_removed_from_input() {
        let p = Responses::default()
            .prepare(
                &cfg(),
                &req(vec![
                    json!({"role":"system","content":"你是助手"}),
                    json!({"role":"user","content":"hi"}),
                ]),
            )
            .unwrap();
        assert_eq!(p.body["instructions"], "你是助手");
        let input = p.body["input"].to_string();
        assert!(!input.contains("你是助手"), "{input}");
        assert_eq!(p.body["input"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn tool_calls_become_function_call_items_and_results_become_outputs() {
        let p = Responses::default().prepare(
                &cfg(),
                &req(vec![
                    json!({"role":"user","content":"跑 ls"}),
                    json!({"role":"assistant","content":"","tool_calls":[
                        {"id":"call_1","type":"function","function":{"name":"shell","arguments":"{\"cmd\":\"ls\"}"}}
                    ]}),
                    json!({"role":"tool","tool_call_id":"call_1","content":"a.txt"}),
                ]),
            )
            .unwrap();
        let input = p.body["input"].to_string();
        assert!(input.contains("\"function_call\""), "{input}");
        assert!(input.contains("\"call_id\":\"call_1\""), "{input}");
        assert!(input.contains("\"function_call_output\""), "{input}");
        assert!(input.contains("a.txt"), "{input}");
    }

    #[test]
    fn json_mode_uses_text_format_and_tools_use_flat_schema() {
        let mut r = req(vec![json!({"role":"user","content":"给 JSON"})]);
        r.json_mode = true;
        r.tools = vec![json!({
            "type":"function",
            "function":{"name":"shell","description":"跑命令",
                        "parameters":{"type":"object","properties":{"cmd":{"type":"string"}}}}
        })];
        let p = Responses::default().prepare(&cfg(), &r).unwrap();
        assert_eq!(p.body["text"]["format"]["type"], "json_object");
        assert_eq!(p.body["tools"][0]["type"], "function");
        assert_eq!(p.body["tools"][0]["name"], "shell");
        assert!(p.body["tools"][0]["parameters"]["properties"]["cmd"].is_object());
        // temperature 不发送（推理模型会 400）
        assert!(p.body.get("temperature").is_none());
    }

    #[test]
    fn images_are_sent_as_input_image_parts() {
        let p = Responses::default()
            .prepare(
                &cfg(),
                &req(vec![json!({"role":"user","content":[
                    {"type":"text","text":"看图"},
                    {"type":"image_url","image_url":{"url":"data:image/png;base64,AAA"}}
                ]})]),
            )
            .unwrap();
        let input = p.body["input"].to_string();
        assert!(input.contains("input_image"), "{input}");
        assert!(input.contains("data:image/png;base64,AAA"), "{input}");
        assert!(input.contains("input_text"), "{input}");
    }

    #[test]
    fn output_items_are_normalized_to_chat_resp() {
        let raw = json!({
            "id": "resp_1", "status": "completed",
            "output": [
                {"type": "message", "role": "assistant",
                 "content": [{"type": "output_text", "text": "第一段"},
                             {"type": "output_text", "text": "第二段"}]},
                {"type": "function_call", "call_id": "call_9", "name": "shell", "arguments": "{\"cmd\":\"ls\"}"}
            ],
            "usage": {"input_tokens": 11, "output_tokens": 7}
        })
        .to_string();
        let r = Responses::default().parse(&raw).unwrap();
        assert_eq!(r.choices[0].message.content, "第一段\n第二段");
        assert_eq!(r.choices[0].finish_reason.as_deref(), Some("tool_calls"));
        let calls = r.choices[0].message.tool_calls.as_ref().unwrap();
        assert_eq!(calls[0].id.as_deref(), Some("call_9"));
        assert_eq!(calls[0].function.as_ref().unwrap().name, "shell");
        let u = r.usage.unwrap();
        assert_eq!((u.prompt_tokens, u.completion_tokens), (11, 7));
    }

    #[test]
    fn incomplete_max_output_tokens_maps_to_length() {
        let raw = json!({
            "status": "incomplete",
            "incomplete_details": {"reason": "max_output_tokens"},
            "output": [{"type": "message", "content": [{"type": "output_text", "text": "半截"}]}]
        })
        .to_string();
        let r = Responses::default().parse(&raw).unwrap();
        assert_eq!(r.choices[0].finish_reason.as_deref(), Some("length"));
        assert_eq!(r.choices[0].message.content, "半截");
    }

    #[test]
    fn error_payload_becomes_llm_http_error() {
        let raw = json!({"error": {"message": "model not found", "type": "invalid_request_error"}})
            .to_string();
        let e = match Responses::default().parse(&raw) {
            Ok(_) => panic!("错误载荷不该解析成功"),
            Err(e) => e.to_string(),
        };
        assert!(e.contains("model not found"), "{e}");
    }
    #[test]
    fn reasoning_level_goes_into_reasoning_object() {
        let mut r = req(vec![json!({"role": "user", "content": "hi"})]);
        r.reasoning = Some(Reasoning::High);
        let body = Responses::default().prepare(&cfg(), &r).unwrap().body;
        assert_eq!(body["reasoning"]["effort"], json!("high"));
        assert_eq!(body["reasoning"]["summary"], json!("auto"));
        assert!(body.get("temperature").is_none());
    }

    #[test]
    fn off_maps_to_lowest_effort() {
        let mut r = req(vec![json!({"role": "user", "content": "hi"})]);
        r.reasoning = Some(Reasoning::Off);
        let body = Responses::default().prepare(&cfg(), &r).unwrap().body;
        assert_eq!(body["reasoning"]["effort"], json!("none"));
    }

    #[test]
    fn xfyun_defaults_to_its_own_base_and_plain_reasoning() {
        let mut c = cfg();
        c.provider = "xfyun".into();
        c.api_base.clear();
        let mut r = req(vec![json!({"role": "user", "content": "hi"})]);
        r.model = "spark-x2.6".into();
        r.reasoning = Some(Reasoning::Medium);
        let p = Responses::new("xfyun").prepare(&c, &r).unwrap();
        assert_eq!(
            p.url,
            "https://maas-api.cn-huabei-1.xf-yun.com/v1/responses"
        );
        let b = &p.body;
        assert_eq!(b["reasoning"]["effort"], json!("medium"));
        assert!(
            b["reasoning"].get("summary").is_none(),
            "星火没有 summary 字段"
        );
        assert!(
            b.get("include").is_none(),
            "星火不支持 encrypted_content 回放"
        );
        assert!(!Responses::new("xfyun").caps().images);
    }

    #[test]
    fn reasoning_asks_for_encrypted_content_in_replay() {
        let mut r = req(vec![json!({"role": "user", "content": "hi"})]);
        r.reasoning = Some(Reasoning::XHigh);
        let body = Responses::default().prepare(&cfg(), &r).unwrap().body;
        assert_eq!(body["reasoning"]["effort"], json!("xhigh"));
        assert_eq!(body["include"], json!(["reasoning.encrypted_content"]));
    }
}
