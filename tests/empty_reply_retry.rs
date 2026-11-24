//! LLM 空回复重试端到端验证：mock 上游对「空回复」场景的两种行为——
//! ① 首次返回空 content，重试后返回正常回复 → complete 成功且共 2 次请求；
//! ② 始终返回空 → 报「空回复（重试后仍空）」且共 2 次请求（不无限重试）。
//! ③ complete_with_tools：首轮空+无 tool_calls，重试后带 tool_calls → 成功且 2 次请求。

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::Path;
use std::sync::Arc;

use minibot::config::LlmCfg;
use minibot::llm::{LlmClient, RouteKind};
use minibot::store::db::{self, Db};

/// mock 上游：按预置脚本逐个返回响应体（取尽后重复最后一个）。
fn spawn_mock(script: Vec<String>) -> (String, Arc<std::sync::Mutex<Vec<String>>>) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    let bodies: Arc<std::sync::Mutex<Vec<String>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
    let sink = bodies.clone();
    let script = Arc::new(std::sync::Mutex::new(script));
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
            let head = String::from_utf8_lossy(&raw[..head_end]).to_lowercase();
            let len: usize = head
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
                .push(String::from_utf8_lossy(&body).to_string());

            let idx = {
                let mut sc = script.lock().unwrap();
                if sc.len() > 1 {
                    sc.remove(0)
                } else {
                    sc.last().cloned().unwrap_or_default()
                }
            };
            let out = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                idx.len(),
                idx
            );
            let _ = s.write_all(out.as_bytes());
        }
    });
    (format!("http://127.0.0.1:{port}/v1"), bodies)
}

fn body_empty() -> String {
    serde_json::json!({
        "id": "mock", "object": "chat.completion", "model": "mock",
        "choices": [{"index": 0, "finish_reason": "stop",
                     "message": {"role": "assistant", "content": ""}}],
        "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2}
    })
    .to_string()
}

fn body_text(t: &str) -> String {
    serde_json::json!({
        "id": "mock", "object": "chat.completion", "model": "mock",
        "choices": [{"index": 0, "finish_reason": "stop",
                     "message": {"role": "assistant", "content": t}}],
        "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2}
    })
    .to_string()
}

fn body_tool_call() -> String {
    serde_json::json!({
        "id": "mock", "object": "chat.completion", "model": "mock",
        "choices": [{"index": 0, "finish_reason": "tool_calls",
                     "message": {"role": "assistant", "content": "",
                                 "tool_calls": [{"id": "call_1", "type": "function",
                                                 "function": {"name": "shell", "arguments": "{}"}}]}}],
        "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2}
    })
    .to_string()
}

fn client(base: &str) -> LlmClient {
    let cfg = LlmCfg {
        api_base: base.to_string(),
        api_key: "test".into(),
        ..LlmCfg::default()
    };
    LlmClient::new(&cfg)
}

fn db_tmp(tag: &str) -> Db {
    let dir =
        std::env::temp_dir().join(format!("minibot-empty-retry-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_file(&dir);
    db::open(&dir).unwrap()
}

#[tokio::test]
async fn empty_reply_is_retried_once_and_succeeds() {
    let (base, bodies) = spawn_mock(vec![body_empty(), body_text("恢复好了")]);
    let db = db_tmp("ok");
    let got = client(&base)
        .complete(
            RouteKind::Qa,
            &[serde_json::json!({"role":"user","content":"hi"})],
            false,
            "c:t",
            "tr1",
            &db,
        )
        .await
        .unwrap();
    assert_eq!(got, "恢复好了");
    assert_eq!(bodies.lock().unwrap().len(), 2, "空回复后应恰好重试 1 次");
}

#[tokio::test]
async fn persistent_empty_reply_fails_after_one_retry() {
    let (base, bodies) = spawn_mock(vec![body_empty()]);
    let db = db_tmp("bad");
    let err = client(&base)
        .complete(
            RouteKind::Qa,
            &[serde_json::json!({"role":"user","content":"hi"})],
            false,
            "c:t",
            "tr2",
            &db,
        )
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("空回复（重试后仍空）"),
        "实际：{err}"
    );
    assert_eq!(
        bodies.lock().unwrap().len(),
        2,
        "重试 1 次后必须放弃，不无限重试"
    );
}

#[tokio::test]
async fn tool_loop_empty_reply_retries_then_gets_tool_calls() {
    let (base, bodies) = spawn_mock(vec![body_empty(), body_tool_call()]);
    let db = db_tmp("tools");
    let out = client(&base)
        .complete_with_tools(
            RouteKind::ToolCall,
            &[serde_json::json!({"role":"user","content":"hi"})],
            &[],
            "c:t",
            "tr3",
            &db,
        )
        .await
        .unwrap();
    assert_eq!(out.tool_calls.len(), 1);
    assert_eq!(out.tool_calls[0].name, "shell");
    assert_eq!(bodies.lock().unwrap().len(), 2);
    let _ = Path::new("unused");
}
