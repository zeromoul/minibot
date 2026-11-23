//! 人格装配端到端验证：SOUL.md / USER.md 必须真的进到发往模型的 system 消息里，
//! 且硬规则（回复协议）排在人格之前。mock LLM 只回一句纯文本，方便看清请求体。

use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::Arc;

use minibot::config::Config;
use minibot::hotcfg::HotCfg;
use minibot::qq::api::QqApi;
use minibot::qq::token::TokenManager;
use minibot::runtime::Runtime;
use minibot::store::db;

/// mock 只回纯文本 finish_reason=stop，并把每个请求体存入 sink。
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
                    "finish_reason": "stop",
                    "message": {"role": "assistant", "content": "{\"text\":\"好的\"}"}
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
async fn soul_and_user_reach_the_model_system_message() {
    let home = std::env::temp_dir().join(format!("mb-persona-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(home.join("SOUL.md"), "# Soul\n\n说话要毒舌，先给结论。\n").unwrap();
    std::fs::write(home.join("USER.md"), "# User\n\n用户叫 Captain。\n").unwrap();
    // persona 从 service::home() 读，这里只影响本进程（本文件只有这一条测试）
    unsafe { std::env::set_var("MINIBOT_HOME", &home) };

    let (base, bodies) = spawn_mock();
    let mut cfg = Config::default();
    cfg.llm.api_base = base;
    cfg.llm.api_key = "test-key".into();
    cfg.llm.model = "mock".into();
    cfg.guard.admin_openids = vec!["u".into()];

    let dir = std::env::temp_dir().join(format!("mb-persona-db-{}", std::process::id()));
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

    rt.direct_reply(
        "今天有什么要注意的",
        "conv-p",
        "trace-p",
        "",
        vec![],
        "msg-p",
        "user-1",
        minibot::persona::PersonaKind::Main,
    )
    .await
    .unwrap();

    let all = bodies.lock().unwrap().clone();
    assert_eq!(all.len(), 1, "应只有一次请求，实际 {all:#?}");
    let body: serde_json::Value = serde_json::from_str(&all[0]).unwrap();
    let sys = body["messages"][0]["content"]
        .as_str()
        .expect("首条消息必须是 system");
    let soul_at = sys.find("## 人格内核（SOUL.md）").expect("SOUL 段缺失");
    let user_at = sys.find("## 用户画像（USER.md）").expect("USER 段缺失");
    let base_at = sys.find("你是 minibot").expect("硬规则缺失");
    assert!(sys.contains("说话要毒舌"), "SOUL 内容缺失：{sys}");
    assert!(sys.contains("用户叫 Captain"), "USER 内容缺失：{sys}");
    assert!(base_at < soul_at, "硬规则必须排在人格之前");
    assert!(soul_at < user_at, "SOUL 必须排在 USER 之前");

    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&home);
}
