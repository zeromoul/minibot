//! 直答工具预算端到端验证：mock LLM 永远请求工具，断言
//! ① 轮数上限来自配置；② 到顶后发一次**不带 tools** 的收尾请求；
//! ③ 收尾无效时回复里带兜底说明而不是硬错误。

use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::Arc;

use minibot::config::Config;
use minibot::hotcfg::HotCfg;
use minibot::qq::api::QqApi;
use minibot::qq::token::TokenManager;
use minibot::runtime::Runtime;
use minibot::store::db;

/// 极简 OpenAI 兼容 mock：每个请求 body 存下来，回一个指向不存在工具的 tool_call
/// （工具执行失败 → 循环继续，从而走到预算耗尽分支）。
fn spawn_mock() -> (String, Arc<std::sync::Mutex<Vec<String>>>) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    let bodies: Arc<std::sync::Mutex<Vec<String>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
    let sink = bodies.clone();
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

            let resp = serde_json::json!({
                "id": "mock", "object": "chat.completion", "model": "mock",
                "choices": [{
                    "index": 0,
                    "finish_reason": "tool_calls",
                    "message": {
                        "role": "assistant",
                        "content": "",
                        "tool_calls": [{
                            "id": "call_1", "type": "function",
                            "function": {"name": "no_such_tool", "arguments": "{}"}
                        }]
                    }
                }],
                "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2}
            })
            .to_string();
            let out = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                resp.len(),
                resp
            );
            let _ = s.write_all(out.as_bytes());
            let _ = s.flush();
        }
    });
    (format!("http://127.0.0.1:{port}/v1"), bodies)
}

#[tokio::test]
async fn budget_exhaustion_sends_no_tools_finalization() {
    let (base, bodies) = spawn_mock();

    let mut cfg = Config::default();
    cfg.llm.api_base = base;
    cfg.llm.api_key = "test-key".into();
    cfg.llm.model = "mock".into();
    cfg.agent.max_direct_tool_rounds = 2; // 小预算便于快速触发
    cfg.guard.admin_openids = vec!["u".into()];

    let dir = std::env::temp_dir().join(format!("mb-rounds-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let db_path = dir.join("t.db");
    cfg.memory.db_path = db_path.to_string_lossy().to_string();
    let hot = HotCfg::new(cfg.clone(), dir.join("config.toml"));

    let d = Arc::new(db::open(&db_path).unwrap());
    let api = Arc::new(QqApi::new(
        false,
        Arc::new(TokenManager::new("appid".into(), "secret".into())),
    ));
    let rt = Runtime::new(hot, d, api).await.unwrap();

    let text = rt
        .direct_reply(
            "帮我查一下今天的天气怎么样",
            "conv-t",
            "trace-t",
            "",
            vec![],
            "msg-1",
            "user-1",
            minibot::persona::PersonaKind::Main,
        )
        .await
        .unwrap();

    let all = bodies.lock().unwrap().clone();
    assert_eq!(
        all.len(),
        3,
        "应恰好 3 次请求（2 轮工具 + 1 收尾），实际 {all:#?}"
    );
    let last = &all[2];
    assert!(
        last.contains("本轮工具调用预算已用尽"),
        "收尾请求必须带收尾提示，实际：{last}"
    );
    assert!(
        serde_json::from_str::<serde_json::Value>(last)
            .unwrap()
            .get("tools")
            .is_none(),
        "收尾请求不得携带 tools 字段，实际：{last}"
    );
    assert!(
        text.contains("已达到本轮工具调用上限 2 次"),
        "兜底文案缺失，实际回复：{text}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
