//! Google Gemini（`generateContent`）。
//!
//! 与 OpenAI 形态的硬差异：
//! 1. 模型名在 **URL 路径**里（`/models/{model}:generateContent`）；
//! 2. 消息叫 `contents`，角色是 `user` / `model`（没有 assistant）；
//! 3. system 提示放 `systemInstruction`；
//! 4. 工具结果不是独立 role，而是 `functionResponse` 分片，且要带工具名；
//! 5. 生成参数在 `generationConfig`，JSON 输出用 `responseMimeType`。

use serde_json::{Value, json};

use crate::config::LlmCfg;
use crate::error::{AppError, AppResult};
use crate::llm::client::{ChatResp, Choice, Message, RawFnCall, RawToolCall, Usage};

use super::{
    Caps, ChannelRequest, Prepared, Provider, Reasoning, content_text, map_finish_reason,
    split_data_uri, split_system, tool_parts,
};

const DEFAULT_BASE: &str = "https://generativelanguage.googleapis.com/v1beta";

pub struct Gemini;

impl Provider for Gemini {
    fn name(&self) -> &'static str {
        "gemini"
    }

    fn default_base(&self) -> Option<&'static str> {
        Some(DEFAULT_BASE)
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
        let (system, rest) = split_system(&req.messages);
        let contents = to_gemini_contents(&rest);
        if contents.is_empty() {
            return Err(AppError::ParamError(
                "gemini 请求没有任何非 system 消息".into(),
            ));
        }
        let mut generation = json!({
            "temperature": req.temperature,
        });
        // max_tokens = 0（默认）= 不发 maxOutputTokens，输出上限交给模型
        if req.max_tokens > 0 {
            generation["maxOutputTokens"] = json!(req.max_tokens);
        }
        if req.json_mode {
            generation["responseMimeType"] = json!("application/json");
        }
        if let Some(r) = req.reasoning {
            // Adaptive = 不传 thinkingConfig，把「想多久」交给服务端
            if !matches!(r, Reasoning::Adaptive) {
                generation["thinkingConfig"] =
                    json!({"thinkingBudget": r.budget_tokens(), "includeThoughts": false});
            }
        }
        let mut body = json!({"contents": contents, "generationConfig": generation});
        if !system.is_empty() {
            body["systemInstruction"] = json!({"parts": [{"text": system}]});
        }
        if !req.tools.is_empty() {
            let decls: Vec<Value> = req
                .tools
                .iter()
                .filter_map(tool_parts)
                .map(|(name, description, parameters)| {
                    json!({"name": name, "description": description, "parameters": parameters})
                })
                .collect();
            body["tools"] = json!([{"functionDeclarations": decls}]);
        }
        let base = if cfg.api_base.trim().is_empty() {
            DEFAULT_BASE.to_string()
        } else {
            cfg.api_base.trim_end_matches('/').to_string()
        };
        Ok(Prepared {
            url: format!(
                "{base}/models/{}:generateContent",
                req.model.trim_start_matches("models/")
            ),
            headers: vec![
                ("x-goog-api-key".into(), cfg.api_key.clone()),
                ("Content-Type".into(), "application/json".into()),
            ],
            body,
        })
    }

    fn parse(&self, raw: &str) -> AppResult<ChatResp> {
        let v: Value = serde_json::from_str(raw)
            .map_err(|e| AppError::LlmBadResponse(format!("Gemini 响应解析失败：{e}")))?;
        if let Some(err) = v.get("error") {
            return Err(AppError::LlmHttp(format!(
                "Gemini 返回错误：{}",
                err["message"].as_str().unwrap_or("unknown")
            )));
        }
        let cand = &v["candidates"][0];
        let mut text = String::new();
        let mut calls: Vec<RawToolCall> = Vec::new();
        if let Some(parts) = cand["content"]["parts"].as_array() {
            for (i, p) in parts.iter().enumerate() {
                if let Some(t) = p["text"].as_str() {
                    text.push_str(t);
                }
                if let Some(fc) = p.get("functionCall") {
                    calls.push(RawToolCall {
                        id: Some(format!("call_{i}")),
                        function: Some(RawFnCall {
                            name: fc["name"].as_str().unwrap_or("").to_string(),
                            arguments: fc["args"].to_string(),
                        }),
                    });
                }
            }
        }
        let finish = map_finish_reason(cand["finishReason"].as_str().unwrap_or(""));
        let usage = v.get("usageMetadata").map(|u| Usage {
            prompt_tokens: u["promptTokenCount"].as_u64().unwrap_or(0),
            completion_tokens: u["candidatesTokenCount"].as_u64().unwrap_or(0),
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

/// 内部 messages → Gemini `contents`（角色 user/model，工具结果转 functionResponse）。
fn to_gemini_contents(msgs: &[Value]) -> Vec<Value> {
    // 工具名反查表：Gemini 的 functionResponse 需要 name，而内部 tool 消息只有 tool_call_id
    let mut id_to_name: std::collections::HashMap<String, String> =
        std::collections::HashMap::new();
    for m in msgs {
        if let Some(calls) = m["tool_calls"].as_array() {
            for c in calls {
                if let (Some(id), Some(name)) = (c["id"].as_str(), c["function"]["name"].as_str()) {
                    id_to_name.insert(id.to_string(), name.to_string());
                }
            }
        }
    }
    let mut out: Vec<Value> = Vec::new();
    let mut push = |role: &str, parts: Vec<Value>| {
        if parts.is_empty() {
            return;
        }
        if let Some(last) = out.last_mut()
            && last["role"].as_str() == Some(role)
            && let Some(arr) = last["parts"].as_array_mut()
        {
            arr.extend(parts);
            return;
        }
        out.push(json!({"role": role, "parts": parts}));
    };
    for m in msgs {
        match m["role"].as_str().unwrap_or("user") {
            "assistant" => {
                let mut parts = Vec::new();
                let text = content_text(&m["content"]);
                if !text.is_empty() {
                    parts.push(json!({"text": text}));
                }
                if let Some(calls) = m["tool_calls"].as_array() {
                    for c in calls {
                        let args = c["function"]["arguments"]
                            .as_str()
                            .and_then(|s| serde_json::from_str::<Value>(s).ok())
                            .unwrap_or_else(|| json!({}));
                        parts.push(json!({
                            "functionCall": {
                                "name": c["function"]["name"].as_str().unwrap_or(""),
                                "args": args,
                            }
                        }));
                    }
                }
                push("model", parts);
            }
            "tool" => {
                let id = m["tool_call_id"].as_str().unwrap_or("");
                let name = id_to_name
                    .get(id)
                    .cloned()
                    .unwrap_or_else(|| "tool".to_string());
                let body = content_text(&m["content"]);
                push(
                    "user",
                    vec![json!({
                        "functionResponse": {"name": name, "response": {"content": body}}
                    })],
                );
            }
            _ => {
                let mut parts = Vec::new();
                if let Some(arr) = m["content"].as_array() {
                    for p in arr {
                        if p["type"].as_str() == Some("image_url") {
                            let uri = p["image_url"]["url"].as_str().unwrap_or("");
                            if let Some((mime, data)) = split_data_uri(uri) {
                                parts.push(json!({
                                    "inlineData": {"mimeType": mime, "data": data}
                                }));
                                continue;
                            }
                        }
                        let t = p["text"].as_str().unwrap_or("");
                        if !t.is_empty() {
                            parts.push(json!({"text": t}));
                        }
                    }
                } else {
                    let t = content_text(&m["content"]);
                    if !t.is_empty() {
                        parts.push(json!({"text": t}));
                    }
                }
                push("user", parts);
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
            provider: "gemini".into(),
            api_key: "AIza-test".into(),
            ..LlmCfg::default()
        }
    }

    fn req(json_mode: bool, tools: Vec<Value>) -> ChannelRequest {
        ChannelRequest {
            model: "gemini-2.5-pro".into(),
            messages: vec![
                json!({"role": "system", "content": "你是助手"}),
                json!({"role": "user", "content": "hi"}),
            ],
            max_tokens: 256,
            temperature: 0.4,
            json_mode,
            tools,
            reasoning: None,
        }
    }

    #[test]
    fn model_goes_into_the_url_path_with_default_base() {
        let p = Gemini.prepare(&cfg(), &req(false, vec![])).unwrap();
        assert_eq!(
            p.url,
            "https://generativelanguage.googleapis.com/v1beta/models/gemini-2.5-pro:generateContent"
        );
        assert!(p.headers.iter().any(|(k, _)| k == "x-goog-api-key"));
        assert_eq!(p.body["systemInstruction"]["parts"][0]["text"], "你是助手");
        assert_eq!(p.body["contents"][0]["role"], "user");
    }

    #[test]
    fn json_mode_sets_response_mime_type() {
        let p = Gemini.prepare(&cfg(), &req(true, vec![])).unwrap();
        assert_eq!(
            p.body["generationConfig"]["responseMimeType"],
            "application/json"
        );
    }

    #[test]
    fn tools_become_function_declarations() {
        let tools = vec![
            json!({"type":"function","function":{"name":"shell","description":"d","parameters":{"type":"object"}}}),
        ];
        let p = Gemini.prepare(&cfg(), &req(false, tools)).unwrap();
        assert_eq!(
            p.body["tools"][0]["functionDeclarations"][0]["name"],
            "shell"
        );
    }

    #[test]
    fn tool_results_carry_the_function_name() {
        let msgs = vec![
            json!({"role": "user", "content": "ls"}),
            json!({"role": "assistant", "content": null, "tool_calls": [
                {"id": "a1", "type": "function", "function": {"name": "shell", "arguments": "{\"cmd\":\"ls\"}"}}
            ]}),
            json!({"role": "tool", "tool_call_id": "a1", "content": "a.txt"}),
        ];
        let out = to_gemini_contents(&msgs);
        assert_eq!(out.len(), 3);
        assert_eq!(out[1]["role"], "model");
        assert_eq!(out[1]["parts"][0]["functionCall"]["name"], "shell");
        assert_eq!(out[2]["parts"][0]["functionResponse"]["name"], "shell");
    }

    #[test]
    fn response_is_normalized() {
        let raw = r#"{"candidates":[{"content":{"parts":[{"text":"你好"},{"functionCall":{"name":"shell","args":{"cmd":"ls"}}}]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":9,"candidatesTokenCount":4}}"#;
        let r = Gemini.parse(raw).unwrap();
        assert_eq!(r.choices[0].message.content, "你好");
        let calls = r.choices[0].message.tool_calls.as_ref().unwrap();
        assert_eq!(calls[0].function.as_ref().unwrap().name, "shell");
        assert_eq!(r.choices[0].finish_reason.as_deref(), Some("stop"));
        let u = r.usage.unwrap();
        assert_eq!((u.prompt_tokens, u.completion_tokens), (9, 4));
    }

    #[test]
    fn error_payload_surfaces_as_http_error() {
        let raw =
            r#"{"error":{"code":400,"message":"API key not valid","status":"INVALID_ARGUMENT"}}"#;
        let e = Gemini.parse(raw).unwrap_err().to_string();
        assert!(e.contains("API key not valid"), "{e}");
    }
    #[test]
    fn thinking_budget_lands_in_generation_config() {
        let mut r = req(false, Vec::new());
        r.reasoning = Some(Reasoning::Low);
        let body = Gemini.prepare(&cfg(), &r).unwrap().body;
        assert_eq!(
            body["generationConfig"]["thinkingConfig"]["thinkingBudget"],
            json!(1024)
        );
        assert_eq!(
            body["generationConfig"]["thinkingConfig"]["includeThoughts"],
            json!(false)
        );
    }

    #[test]
    fn off_means_zero_budget() {
        let mut r = req(false, Vec::new());
        r.reasoning = Some(Reasoning::Off);
        let body = Gemini.prepare(&cfg(), &r).unwrap().body;
        assert_eq!(
            body["generationConfig"]["thinkingConfig"]["thinkingBudget"],
            json!(0)
        );
    }

    #[test]
    fn adaptive_leaves_thinking_config_absent() {
        let mut r = req(false, Vec::new());
        r.reasoning = Some(Reasoning::Adaptive);
        let body = Gemini.prepare(&cfg(), &r).unwrap().body;
        assert!(
            body["generationConfig"].get("thinkingConfig").is_none(),
            "动态思考不显式给预算"
        );
    }
}
