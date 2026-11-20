//! QQ OpenAPI v2 客户端：
//! - GET  /gateway                                    → wss 接入点
//! - POST /v2/groups/{group_openid}/messages          → 群消息
//! - POST /v2/users/{user_openid}/messages            → 单聊消息
//!
//! 被动回复：群聊 msg_id 60 分钟有效（每条 ≤5 次，管理员群 50 次）；单聊 C2C 5 分钟有效。
//! msg_seq 与 msg_id 联合去重。主动消息走频控（60/30 qpm Bot 维度 + 20/qpm 单关系）。
//! 主动消息：不带 msg_id（月度 4 条限额，调用方自行计数）。
use crate::qq::token::TokenManager;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::time::Duration;
use tracing::{debug, warn};

#[derive(Debug, Clone)]
pub struct QqApi {
    http: Client,
    token: Arc<TokenManager>,
    /// OpenAPI base：sandbox.api.sgroup.qq.com / api.sgroup.qq.com
    base: String,
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct SendMsg {
    /// 0 文本 / 2 markdown / 7 富媒体 / 8 卡片
    pub msg_type: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    /// 被动回复：来源事件的 msg_id（群 AT 事件 / C2C 事件的 d.msg_id）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub msg_id: Option<String>,
    /// 同一 msg_id 的回复序号，从 1 开始递增去重
    #[serde(skip_serializing_if = "Option::is_none")]
    pub msg_seq: Option<u32>,
    /// msg_type=7 时：{file_info}
    #[serde(skip_serializing_if = "Option::is_none")]
    pub media: Option<serde_json::Value>,
}

#[derive(Debug, Deserialize)]
pub struct SendResp {
    #[serde(default)]
    id: String,
    /// QQ 服务端回执消息时间戳（预留排错展示，当前不消费）
    #[allow(dead_code)]
    #[serde(default)]
    timestamp: String,
    #[serde(default)]
    code: i64,
    #[serde(default)]
    message: String,
}

#[derive(Debug, Deserialize)]
struct GatewayResp {
    url: String,
}

fn http() -> Client {
    Client::builder()
        .timeout(Duration::from_secs(20))
        .build()
        .expect("reqwest client")
}

impl QqApi {
    pub fn new(sandbox: bool, token: Arc<TokenManager>) -> Self {
        let base = if sandbox {
            "https://sandbox.api.sgroup.qq.com".to_string()
        } else {
            "https://api.sgroup.qq.com".to_string()
        };
        Self {
            http: http(),
            token,
            base,
        }
    }

    /// 暴露原始 access_token 给网关层（QQBot 前缀由调用方拼）
    pub async fn token_string(&self) -> Result<String, String> {
        self.token.token().await
    }

    async fn auth_header(&self) -> Result<String, String> {
        Ok(format!("QQBot {}", self.token.token().await?))
    }

    /// 获取 WebSocket 接入点，如 wss://api.sgroup.qq.com/websocket/
    pub async fn gateway_url(&self) -> Result<String, String> {
        let auth = self.auth_header().await?;
        let t0 = std::time::Instant::now();
        debug!("GET {}/gateway", self.base);
        let resp = self
            .http
            .get(format!("{}/gateway", self.base))
            .header("Authorization", auth)
            .send()
            .await
            .map_err(|e| format!("GET /gateway 失败: {e}"))?;
        let status = resp.status();
        let g: GatewayResp = resp
            .json()
            .await
            .map_err(|e| format!("/gateway 解析失败({status}): {e}"))?;
        debug!(status = %status, url = %g.url, ms = t0.elapsed().as_millis(), "GET /gateway 完成");
        Ok(g.url)
    }

    /// 群消息发送。msg_id+msg_seq 由调用方维护（msg_seq 每 msg_id 独立递增）。
    pub async fn send_group(&self, group_openid: &str, msg: &SendMsg) -> Result<SendResp, String> {
        self.send(&format!("/v2/groups/{group_openid}/messages"), msg)
            .await
    }

    /// 单聊消息发送。
    pub async fn send_c2c(&self, user_openid: &str, msg: &SendMsg) -> Result<SendResp, String> {
        self.send(&format!("/v2/users/{user_openid}/messages"), msg)
            .await
    }

    async fn send(&self, path: &str, msg: &SendMsg) -> Result<SendResp, String> {
        let auth = self.auth_header().await?;
        let req_body = serde_json::to_string(msg).unwrap_or_default();
        debug!(path, body = %crate::logging::truncate(&req_body, 400), "POST {path} 请求");
        let t0 = std::time::Instant::now();
        let resp = self
            .http
            .post(format!("{}{path}", self.base))
            .header("Authorization", auth)
            .json(msg)
            .send()
            .await
            .map_err(|e| format!("POST {path} 网络失败: {e}"))?;
        let status = resp.status();
        let body: SendResp = resp
            .json()
            .await
            .map_err(|e| format!("POST {path} 解析失败({status}): {e}"))?;
        debug!(
            path, status = %status, code = body.code, ms = t0.elapsed().as_millis(),
            body = %crate::logging::truncate(&req_body, 200),
            "POST {path} 响应: {} (id={})", body.message, body.id
        );
        if body.code != 0 {
            warn!(%status, code = body.code, %body.message, path, req = %crate::logging::truncate(&req_body, 400), "QQ 发送失败");
            if body.message.contains("token") || body.message.contains("鉴权") {
                self.token.invalidate();
            }
            return Err(format!(
                "QQ send code={} message={}",
                body.code, body.message
            ));
        }
        Ok(body)
    }
}
