//! 供应商适配端到端验证：同一套上层调用（`LlmClient::complete`）在
//! openai / anthropic / gemini 三种 `[llm].provider` 下，发出的 URL、鉴权头、
//! 请求体形态与解析结果都正确——证明「换供应商不改业务代码」。
//!
//! mock 上游按请求路径分派：`/messages` 回 Claude 形态，`generateContent` 回 Gemini 形态，
//! 其余回 OpenAI 形态；同时把每次请求的「首行 + 头 + 体」记录下来供断言。

use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};

use minibot::config::LlmCfg;
use minibot::llm::{LlmClient, RouteKind};
use minibot::store::db::{self, Db};

type Captured = Arc<Mutex<Vec<String>>>;

fn spawn_mock() -> (String, Captured) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    let captured: Captured = Arc::new(Mutex::new(Vec::new()));
    let sink = captured.clone();
    std::thread::spawn(move || {
        for stream in l.incoming() {
            let mut s = match stream {
                Ok(s) => s,
                Err(_) => break,
            };
            let mut raw = Vec::new();
            let mut buf = [0u8; 4096];
            let head_end = loop {
                let n = match s.read(&mut buf) {
                    Ok(0) | Err(_) => break 0,
                    Ok(n) => n,
                };
                raw.extend_from_slice(&buf[..n]);
                if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                    break pos + 4;
                }
            };
            if head_end == 0 {
                continue;
            }
            let head = String::from_utf8_lossy(&raw[..head_end]).to_string();
            let lower = head.to_lowercase();
            let len: usize = lower
                .lines()
                .find_map(|l| l.strip_prefix("content-length:"))
                .and_then(|v| v.trim().parse().ok())
                .unwrap_or(0);
            let mut body = raw[head_end..].to_vec();
            while body.len() < len {
                match s.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => body.extend_from_slice(&buf[..n]),
                }
            }
            let body = String::from_utf8_lossy(&body).to_string();
            sink.lock().unwrap().push(format!("{head}--BODY--{body}"));

            let payload = if head.contains("/responses") {
                // OpenAI Responses API 形态（output 条目数组）
                serde_json::json!({
                    "id": "resp_mock", "object": "response", "status": "completed",
                    "model": "gpt-mock",
                    "output": [
                        {"type": "message", "role": "assistant",
                         "content": [{"type": "output_text", "text": "Responses 说：收到"}]}
                    ],
                    "usage": {"input_tokens": 8, "output_tokens": 5}
                })
                .to_string()
            } else if head.contains("/messages") {
                // Claude Messages API 形态
                serde_json::json!({
                    "id": "msg_mock", "type": "message", "role": "assistant",
                    "model": "claude-mock",
                    "content": [{"type": "text", "text": "Claude 说：收到"}],
                    "stop_reason": "end_turn",
                    "usage": {"input_tokens": 5, "output_tokens": 4}
                })
                .to_string()
            } else if head.contains("generateContent") {
                // Gemini generateContent 形态
                serde_json::json!({
                    "candidates": [{
                        "content": {"role": "model", "parts": [{"text": "Gemini 说：收到"}]},
                        "finishReason": "STOP"
                    }],
                    "usageMetadata": {"promptTokenCount": 6, "candidatesTokenCount": 3}
                })
                .to_string()
            } else {
                // OpenAI 兼容形态
                serde_json::json!({
                    "id": "mock", "object": "chat.completion", "model": "mock",
                    "choices": [{"index": 0, "finish_reason": "stop",
                                 "message": {"role": "assistant", "content": "OpenAI 说：收到"}}],
                    "usage": {"prompt_tokens": 2, "completion_tokens": 2, "total_tokens": 4}
                })
                .to_string()
            };
            let out = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                payload.len(),
                payload
            );
            let _ = s.write_all(out.as_bytes());
        }
    });
    (format!("http://127.0.0.1:{port}/v1"), captured)
}

fn client(provider: &str, base: &str) -> LlmClient {
    client_with(provider, "", base)
}

fn client_with(provider: &str, protocol: &str, base: &str) -> LlmClient {
    let cfg = LlmCfg {
        provider: provider.into(),
        protocol: protocol.into(),
        api_base: base.to_string(),
        api_key: "test-key".into(),
        model: "mock-model".into(),
        small_model: "mock-model".into(),
        ..LlmCfg::default()
    };
    LlmClient::new(&cfg)
}

fn db_tmp(tag: &str) -> Db {
    let dir = std::env::temp_dir().join(format!("minibot-provider-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_file(&dir);
    db::open(&dir).unwrap()
}

async fn ask(c: &LlmClient, tag: &str) -> String {
    let db = db_tmp(tag);
    c.complete(
        RouteKind::Qa,
        &[
            serde_json::json!({"role": "system", "content": "你是助手"}),
            serde_json::json!({"role": "user", "content": "hi"}),
        ],
        false,
        "c2c:t",
        "tr1",
        &db,
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn openai_family_hits_chat_completions_with_bearer() {
    let (base, cap) = spawn_mock();
    let got = ask(&client("openai", &base), "openai").await;
    assert_eq!(got, "OpenAI 说：收到");
    let req = cap.lock().unwrap().last().unwrap().clone();
    assert!(req.contains("POST /v1/chat/completions"), "{req}");
    assert!(
        req.to_lowercase()
            .contains("authorization: bearer test-key"),
        "{req}"
    );
    assert!(req.contains("\"role\":\"system\""), "{req}");
}

#[tokio::test]
async fn anthropic_hits_messages_with_x_api_key_and_top_level_system() {
    let (base, cap) = spawn_mock();
    let got = ask(&client("anthropic", &base), "anthropic").await;
    assert_eq!(got, "Claude 说：收到");
    let req = cap.lock().unwrap().last().unwrap().clone();
    assert!(req.contains("POST /v1/messages"), "{req}");
    assert!(req.to_lowercase().contains("x-api-key: test-key"), "{req}");
    assert!(
        req.to_lowercase().contains("anthropic-version: 2023-06-01"),
        "{req}"
    );
    let body = req.split("--BODY--").nth(1).unwrap();
    assert!(body.contains("\"system\":\"你是助手\""), "{body}");
    // system 不再占用 messages 槽位
    assert!(!body.contains("\"role\":\"system\""), "{body}");
}

#[tokio::test]
async fn gemini_puts_model_in_url_and_uses_generation_config() {
    let (base, cap) = spawn_mock();
    let got = ask(&client("gemini", &base), "gemini").await;
    assert_eq!(got, "Gemini 说：收到");
    let req = cap.lock().unwrap().last().unwrap().clone();
    assert!(
        req.contains("POST /v1/models/mock-model:generateContent"),
        "{req}"
    );
    assert!(
        req.to_lowercase().contains("x-goog-api-key: test-key"),
        "{req}"
    );
    let body = req.split("--BODY--").nth(1).unwrap();
    assert!(body.contains("\"systemInstruction\""), "{body}");
    assert!(body.contains("\"generationConfig\""), "{body}");
    assert!(body.contains("\"role\":\"user\""), "{body}");
}

#[tokio::test]
async fn responses_api_uses_instructions_and_output_items() {
    let (base, cap) = spawn_mock();
    // 显式预算（0 = 不发 max_output_tokens，见 default_max_tokens_zero_omits_budget_field）
    let cfg = LlmCfg {
        provider: "responses".into(),
        api_base: base.clone(),
        api_key: "test-key".into(),
        model: "mock-model".into(),
        small_model: "mock-model".into(),
        max_tokens: 512,
        ..LlmCfg::default()
    };
    let c = LlmClient::new(&cfg);
    let got = ask(&c, "responses").await;
    assert_eq!(got, "Responses 说：收到");
    let req = cap.lock().unwrap().last().unwrap().clone();
    assert!(req.contains("POST /v1/responses"), "{req}");
    assert!(
        req.to_lowercase()
            .contains("authorization: bearer test-key"),
        "{req}"
    );
    let body = req.split("--BODY--").nth(1).unwrap();
    assert!(body.contains("\"instructions\":\"你是助手\""), "{body}");
    assert!(body.contains("\"max_output_tokens\""), "{body}");
    assert!(!body.contains("\"messages\""), "{body}");
    assert!(!body.contains("\"temperature\""), "推理模型会 400：{body}");
}

#[tokio::test]
async fn tool_request_round_trips_through_anthropic() {
    let (base, _cap) = spawn_mock();
    let db = db_tmp("anth-tools");
    let tools = vec![serde_json::json!({
        "type": "function",
        "function": {"name": "shell", "description": "跑命令",
                     "parameters": {"type": "object", "properties": {"cmd": {"type": "string"}}}}
    })];
    let out = client("anthropic", &base)
        .complete_with_tools(
            RouteKind::ToolCall,
            &[serde_json::json!({"role": "user", "content": "跑 ls"})],
            &tools,
            "c2c:t",
            "tr2",
            &db,
        )
        .await
        .unwrap();
    assert_eq!(out.content, "Claude 说：收到");
    assert!(out.tool_calls.is_empty(), "mock 没给 tool_use 块");
}

#[tokio::test]
async fn third_party_vendor_can_speak_the_responses_protocol() {
    // 关键场景：供应商名是自家的，但它对外提供 Responses 协议
    let (base, cap) = spawn_mock();
    let got = ask(&client_with("my-vendor", "responses", &base), "my-vendor").await;
    assert_eq!(got, "Responses 说：收到");
    let req = cap.lock().unwrap().last().unwrap().clone();
    assert!(req.contains("POST /v1/responses"), "{req}");
}

#[test]
fn unknown_vendor_still_runs_on_the_default_chat_protocol() {
    // 供应商名只是标签：不认识也不影响运行，按 chat（OpenAI 兼容）发请求
    let c = client("no-such-provider", "http://127.0.0.1:1/v1");
    assert!(c.available());
}

/// 只认 Chat Completions 的网关：`/responses` 一律 404，其余 200。
/// 用来验证「主协议被拒 → 换备用协议」。
fn spawn_chat_only_mock() -> (String, Captured) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    let captured: Captured = Arc::new(Mutex::new(Vec::new()));
    let sink = captured.clone();
    std::thread::spawn(move || {
        for stream in l.incoming() {
            let mut s = match stream {
                Ok(s) => s,
                Err(_) => break,
            };
            let mut raw = Vec::new();
            let mut buf = [0u8; 4096];
            let head_end = loop {
                let n = match s.read(&mut buf) {
                    Ok(0) | Err(_) => break 0,
                    Ok(n) => n,
                };
                raw.extend_from_slice(&buf[..n]);
                if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                    break pos + 4;
                }
            };
            if head_end == 0 {
                continue;
            }
            let head = String::from_utf8_lossy(&raw[..head_end]).to_string();
            let lower = head.to_lowercase();
            let len: usize = lower
                .lines()
                .find_map(|l| l.strip_prefix("content-length:"))
                .and_then(|v| v.trim().parse().ok())
                .unwrap_or(0);
            let mut body = raw[head_end..].to_vec();
            while body.len() < len {
                match s.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => body.extend_from_slice(&buf[..n]),
                }
            }
            sink.lock()
                .unwrap()
                .push(format!("{head}--BODY--{}", String::from_utf8_lossy(&body)));

            let out = if head.contains("/responses") {
                "HTTP/1.1 404 Not Found\r\nContent-Type: application/json\r\nContent-Length: 31\r\nConnection: close\r\n\r\n{\"error\":{\"message\":\"no such route}}"
                    .to_string()
            } else {
                let payload = serde_json::json!({
                    "id": "mock", "object": "chat.completion", "model": "mock",
                    "choices": [{"index": 0, "finish_reason": "stop",
                                 "message": {"role": "assistant", "content": "退到 chat 成功"}}],
                    "usage": {"prompt_tokens": 2, "completion_tokens": 2, "total_tokens": 4}
                })
                .to_string();
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    payload.len(),
                    payload
                )
            };
            let _ = s.write_all(out.as_bytes());
        }
    });
    (format!("http://127.0.0.1:{port}/v1"), captured)
}

fn client_with_fallback(
    provider: &str,
    protocol: &str,
    fallback: &[&str],
    base: &str,
) -> LlmClient {
    let cfg = LlmCfg {
        provider: provider.into(),
        protocol: protocol.into(),
        protocol_fallback: fallback.iter().map(|s| s.to_string()).collect(),
        api_base: base.to_string(),
        api_key: "test-key".into(),
        model: "mock-model".into(),
        small_model: "mock-model".into(),
        ..LlmCfg::default()
    };
    LlmClient::new(&cfg)
}

#[tokio::test]
async fn rejected_protocol_falls_back_to_the_next_one() {
    let (base, cap) = spawn_chat_only_mock();
    let c = client_with_fallback("my-vendor", "responses", &["chat"], &base);
    let got = ask(&c, "fallback").await;
    assert_eq!(got, "退到 chat 成功");
    let reqs = cap.lock().unwrap().clone();
    assert_eq!(reqs.len(), 2, "应先打 responses 再退 chat：{reqs:#?}");
    assert!(reqs[0].contains("POST /v1/responses"), "{:?}", reqs[0]);
    assert!(
        reqs[1].contains("POST /v1/chat/completions"),
        "{:?}",
        reqs[1]
    );
}

#[tokio::test]
async fn responses_alone_still_gets_an_automatic_chat_fallback() {
    // 没显式配 protocol_fallback：Responses 主协议失败后自动试 chat
    let (base, cap) = spawn_chat_only_mock();
    let c = client_with("openai", "responses", &base);
    let got = ask(&c, "auto-fallback").await;
    assert_eq!(got, "退到 chat 成功");
    assert_eq!(cap.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn failing_protocol_opens_the_circuit_so_later_calls_skip_it() {
    let (base, cap) = spawn_chat_only_mock();
    let c = client_with_fallback("my-vendor", "responses", &["chat"], &base);
    // 第一次：responses 404 → chat 成功（熔断计数 1）
    assert_eq!(ask(&c, "circuit-1").await, "退到 chat 成功");
    // 第二次：再 404 一次就把 responses 熔断（计数 2）
    assert_eq!(ask(&c, "circuit-2").await, "退到 chat 成功");
    let before = cap.lock().unwrap().len();
    // 第三次：responses 已在冷却中，只应该有 chat 一次请求
    assert_eq!(ask(&c, "circuit-3").await, "退到 chat 成功");
    let reqs = cap.lock().unwrap().clone();
    let last = &reqs[before..];
    assert_eq!(last.len(), 1, "熔断后不该再打 responses：{last:#?}");
    assert!(
        last[0].contains("POST /v1/chat/completions"),
        "{:?}",
        last[0]
    );
}

#[tokio::test]
async fn xfyun_chat_uses_its_quirks_end_to_end() {
    let (base, cap) = spawn_mock();
    let mut cfg = LlmCfg {
        provider: "xfyun".into(),
        protocol: String::new(),
        api_base: base.clone(),
        api_key: "ak-test".into(),
        model: "spark-x2.6".into(),
        small_model: "spark-x2.6".into(),
        reasoning: "medium".into(),
        ..LlmCfg::default()
    };
    cfg.temperature = 0.3;
    cfg.max_tokens = 512; // 显式预算才发键；0（默认）= 不发，见下一测试
    let c = LlmClient::new(&cfg);
    let got = ask(&c, "xfyun-chat").await;
    assert_eq!(got, "OpenAI 说：收到");
    let reqs = cap.lock().unwrap().clone();
    let last = reqs.last().unwrap();
    assert!(last.contains("POST /v1/chat/completions"), "{last}");
    assert!(
        last.contains("\"max_completion_tokens\":"),
        "星火只认这个键：{last}"
    );
    assert!(!last.contains("\"max_tokens\""), "{last}");
    assert!(
        !last.contains("\"temperature\""),
        "温度固定 1，不该传：{last}"
    );
    assert!(
        last.contains("\"thinking\""),
        "思考走 thinking.type：{last}"
    );
}

/// max_tokens = 0（默认）= 不发任何预算字段，输出上限交给模型自身最大预算。
#[tokio::test]
async fn default_max_tokens_zero_omits_budget_field() {
    let (base, cap) = spawn_mock();
    let cfg = LlmCfg {
        provider: "xfyun".into(),
        api_base: base.clone(),
        api_key: "ak-test".into(),
        model: "spark-x2.6".into(),
        small_model: "spark-x2.6".into(),
        ..LlmCfg::default()
    };
    assert_eq!(cfg.max_tokens, 0, "默认值就是 0（不发预算字段）");
    let c = LlmClient::new(&cfg);
    let got = ask(&c, "xfyun-chat-zero").await;
    assert_eq!(got, "OpenAI 说：收到");
    let last = cap.lock().unwrap().last().unwrap().clone();
    assert!(
        !last.contains("max_completion_tokens") && !last.contains("\"max_tokens\""),
        "默认不发预算字段：{last}"
    );
}
