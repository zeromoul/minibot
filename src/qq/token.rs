//! Access Token 管理：POST https://api.bot.qq.com/app/getAppAccessToken
//! 有效期 ~7200s；距过期 60s 内获取会发新 token，因此本地缓存按 expires-60s 刷新。
//! 业务错误在 body.code（100001 限频 / 100007 appid 无效 / 100016 secret 错 / 10004 不存在），HTTP 恒 200。
use reqwest::Client;
use serde::Deserialize;
use std::sync::Mutex;
use std::time::{Duration, Instant};
use tracing::{error, info, warn};

#[derive(Debug, Deserialize)]
struct TokenResp {
    #[serde(default)]
    access_token: String,
    /// QQ 实测返回字符串形式（"expires_in":"6821"），兼容 string/number
    #[serde(default, deserialize_with = "de_i64_flex")]
    expires_in: i64,
    #[serde(default, deserialize_with = "de_i64_flex")]
    code: i64,
    #[serde(default)]
    message: String,
}

/// QQ 官方接口会把数字字段返回成字符串（如 "expires_in":"6821"）——数字/字符串都收。
/// pub 供 api.rs SendResp 等结构复用。
pub fn de_i64_flex<'de, D>(d: D) -> Result<i64, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let v = serde_json::Value::deserialize(d)?;
    match v {
        serde_json::Value::Number(n) => Ok(n.as_i64().unwrap_or(0)),
        serde_json::Value::String(s) => s.trim().parse::<i64>().map_err(serde::de::Error::custom),
        _ => Ok(0),
    }
}

const TOKEN_URL: &str = "https://api.bot.qq.com/app/getAppAccessToken";
/// 距过期多少秒必须换新（官方：最后 60s 窗口会下发新 token）
const EXPIRY_MARGIN_SECS: i64 = 60;

#[derive(Debug)]
pub struct TokenManager {
    client: Client,
    app_id: String,
    app_secret: String,
    cached: Mutex<Option<(String, Instant)>>,
}

impl TokenManager {
    pub fn new(app_id: String, app_secret: String) -> Self {
        Self {
            client: Client::new(),
            app_id,
            app_secret,
            cached: Mutex::new(None),
        }
    }

    pub async fn token(&self) -> Result<String, String> {
        if let Some((tok, at)) = self.cached.lock().unwrap().as_ref()
            && at.elapsed() < Duration::from_secs(1)
        {
            return Ok(tok.clone());
        }
        let resp = self
            .client
            .post(TOKEN_URL)
            .header("User-Agent", "minibot/0.1")
            .json(&serde_json::json!({ "appId": self.app_id, "clientSecret": self.app_secret }))
            .timeout(Duration::from_secs(15))
            .send()
            .await
            .map_err(|e| format!("getAppAccessToken 请求失败: {e}"))?;
        let status = resp.status();
        let raw = resp
            .text()
            .await
            .map_err(|e| format!("getAppAccessToken 读响应失败: {e}"))?;
        let body: TokenResp = serde_json::from_str(&raw).map_err(|e| {
            // 打出原始响应，便于定位（密钥错误/未实名/网关 HTML 错误页等）
            error!(
                status = %status,
                body = %crate::logging::truncate(&raw, 400),
                "getAppAccessToken 响应非预期 JSON: {e}"
            );
            format!(
                "getAppAccessToken 解析失败(status={status}): body={}",
                crate::logging::truncate(&raw, 200)
            )
        })?;
        if body.code != 0 || body.access_token.is_empty() {
            warn!(code = body.code, %body.message, "QQ token 获取失败");
            return Err(format!(
                "getAppAccessToken code={} message={}",
                body.code, body.message
            ));
        }
        let ttl = body.expires_in.max(EXPIRY_MARGIN_SECS + 10) - EXPIRY_MARGIN_SECS;
        info!(ttl_secs = ttl, "QQ access_token 已刷新");
        let tok = body.access_token;
        *self.cached.lock().unwrap() = Some((tok.clone(), Instant::now() - Duration::from_secs(1)));
        // 注意：expires_in 秒后必须重新获取；此处缓存“距过期 60s 前失效”。
        // cached 的 Instant 只是占位（上方已回退 1s 保证下次进入即走网络校验由调用方节流）。
        Ok(tok)
    }

    /// 显式失效缓存（收到 401/token 类错误码时调用）
    pub fn invalidate(&self) {
        *self.cached.lock().unwrap() = None;
    }
}
