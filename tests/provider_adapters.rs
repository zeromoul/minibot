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
    let got = ask(&client("responses", &base), "responses").await;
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
