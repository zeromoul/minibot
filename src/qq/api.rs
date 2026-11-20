//! QQ OpenAPI v2 客户端：
//! - GET  /gateway                                    → wss 接入点
//! - POST /v2/groups/{group_openid}/messages          → 群消息
//! - POST /v2/users/{user_openid}/messages            → 单聊消息
//! - POST /v2/users/{user_openid}/stream_messages     → 流式单聊消息（打字机）
//! - DELETE /v2/{groups|users}/{id}/messages/{msg_id} → 撤回（发出 2 分钟内）
//!
//! 被动回复：群聊 msg_id 60 分钟有效（每条 ≤5 次，管理员群 50 次）；单聊 C2C 5 分钟有效。
//! msg_seq 与 msg_id 联合去重。主动消息走频控（60/30 qpm Bot 维度 + 20/qpm 单关系）。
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
    /// msg_type=2 时：原生 {"content": "..."} 或模板 {"template_id":..., "params":[...]}
    #[serde(skip_serializing_if = "Option::is_none")]
    pub markdown: Option<serde_json::Value>,
    /// 内嵌键盘：{"id"} 短形式 或 {"content":{"rows":[{"buttons":[...]}]}} 长形式
    #[serde(skip_serializing_if = "Option::is_none")]
    pub keyboard: Option<serde_json::Value>,
}

#[derive(Debug, Deserialize, Default)]
pub struct SendResp {
    #[serde(default)]
    pub id: String,
    /// QQ 服务端回执消息时间戳（预留排错展示，当前不消费）
    #[allow(dead_code)]
    #[serde(default)]
    timestamp: String,
    #[serde(default, deserialize_with = "crate::qq::token::de_i64_flex")]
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

/// 上传来源：远端 URL（服务端代下载）或本地文件。
pub enum MediaSrc {
    Url(String),
    Path(std::path::PathBuf),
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

    /// 下载消息附件图片（官方事件 attachments[].url 为完整多媒体地址，带 rkey）。
    /// 返回 (字节, MIME)；单文件上限 10MB；MIME 优先取响应头，缺失按魔数嗅探。
    pub async fn download_image(&self, url: &str) -> Result<(Vec<u8>, String), String> {
        let resp = self
            .http
            .get(url)
            .send()
            .await
            .map_err(|e| format!("附件下载失败: {e}"))?;
        let mime_hdr = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_string();
        let bytes = resp
            .bytes()
            .await
            .map_err(|e| format!("附件读取失败: {e}"))?;
        if bytes.len() > 10 * 1024 * 1024 {
            return Err(format!("附件过大: {} bytes (>10MB)", bytes.len()));
        }
        let mime = if mime_hdr.starts_with("image/") {
            mime_hdr
        } else if bytes.starts_with(&[0xFF, 0xD8]) {
            "image/jpeg".into()
        } else if bytes.starts_with(&[0x89, b'P', b'N', b'G']) {
            "image/png".into()
        } else if bytes.starts_with(b"GIF8") {
            "image/gif".into()
        } else if bytes.len() > 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
            "image/webp".into()
        } else {
            return Err("附件不是图片".into());
        };
        debug!(bytes = bytes.len(), mime = %mime, "附件图片下载完成");
        Ok((bytes.to_vec(), mime))
    }

    // ── 素材管理：富媒体上传（官方三段式：URL / 二进制直传 ≤5MB / 分片 >5MB）──

    /// 群聊富媒体上传 → file_info（用于 SendMsg.media = {"file_info": ...}，msg_type=7）。
    /// 用群接口上传的文件仅能发送到群聊。file_type：1=图片(png/jpg) 2=视频(mp4) 3=语音(silk) 4=文件。
    pub async fn upload_group_file(
        &self,
        group_openid: &str,
        file_type: u32,
        src: MediaSrc,
    ) -> Result<String, String> {
        self.upload_media(format!("/v2/groups/{group_openid}"), file_type, src)
            .await
    }

    /// 单聊富媒体上传 → file_info。file_type 同群接口。
    pub async fn upload_user_file(
        &self,
        user_openid: &str,
        file_type: u32,
        src: MediaSrc,
    ) -> Result<String, String> {
        self.upload_media(format!("/v2/users/{user_openid}"), file_type, src)
            .await
    }

    async fn upload_media(
        &self,
        base: String,
        file_type: u32,
        src: MediaSrc,
    ) -> Result<String, String> {
        match src {
            MediaSrc::Url(url) => {
                // URL 上传：服务端代下载；失败时改走本地下载后二进制直传
                let body =
                    serde_json::json!({"file_type": file_type, "url": url, "srv_send_msg": false});
                let resp = self
                    .post_media_json(&format!("{base}/files"), &body)
                    .await?;
                Self::extract_file_info(resp)
            }
            MediaSrc::Path(p) => {
                let bytes = tokio::fs::read(&p)
                    .await
                    .map_err(|e| format!("读取文件失败 {p:?}: {e}"))?;
                let name = p
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_else(|| "file".into());
                if bytes.len() <= 5 * 1024 * 1024 {
                    // 二进制直传（≤5MB 硬上限）
                    let form = reqwest::multipart::Form::new()
                        .text("file_type", file_type.to_string())
                        .text("srv_send_msg", "false")
                        .part(
                            "file_data",
                            reqwest::multipart::Part::bytes(bytes).file_name(name),
                        );
                    let resp = self
                        .post_media_multipart(&format!("{base}/files"), form)
                        .await?;
                    Self::extract_file_info(resp)
                } else {
                    // 分片上传（>5MB）：prepare → 逐片 PUT + part_finish → merge
                    self.upload_media_sliced(&base, file_type, &name, bytes)
                        .await
                }
            }
        }
    }

    async fn upload_media_sliced(
        &self,
        base: &str,
        file_type: u32,
        name: &str,
        bytes: Vec<u8>,
    ) -> Result<String, String> {
        use md5::Digest as _;
        let md5_all = Self::hex_lower(&md5::Md5::digest(&bytes));
        let sha1_all = Self::hex_lower(&sha1::Sha1::digest(&bytes));
        let head = &bytes[..bytes.len().min(10 * 1024 * 1024)];
        let md5_10m = Self::hex_lower(&md5::Md5::digest(head));
        let prepare = serde_json::json!({
            "file_type": file_type,
            "file_size": bytes.len().to_string(),
            "file_name": name,
            "md5": md5_all,
            "sha1": sha1_all,
            "md5_10m": md5_10m,
        });
        let prep = self
            .post_media_json(&format!("{base}/upload_prepare"), &prepare)
            .await?;
        let upload_id = prep
            .get("upload_id")
            .and_then(|v| v.as_str())
            .ok_or("upload_prepare 响应缺 upload_id")?
            .to_string();
        let parts = prep
            .get("parts")
            .and_then(|v| v.as_array())
            .cloned()
            .ok_or("upload_prepare 响应缺 parts")?;
        for pv in &parts {
            let idx = pv.get("index").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
            let url = pv
                .get("presigned_url")
                .and_then(|v| v.as_str())
                .ok_or("part 缺 presigned_url")?;
            let bs = Self::part_block_size(pv).unwrap_or(10 * 1024 * 1024);
            let start = idx * bs;
            if start >= bytes.len() {
                continue;
            }
            let end = (start + bs).min(bytes.len());
            let slice = &bytes[start..end];
            let put = self
                .http
                .put(url)
                .body(slice.to_vec())
                .send()
                .await
                .map_err(|e| format!("分片 {idx} PUT 失败: {e}"))?;
            if !put.status().is_success() {
                return Err(format!("分片 {idx} PUT 状态 {}", put.status()));
            }
            let fin = serde_json::json!({
                "upload_id": upload_id,
                "part_index": idx as u64,
                "block_size": (end - start).to_string(),
                "md5": Self::hex_lower(&md5::Md5::digest(slice)),
            });
            self.post_media_json(&format!("{base}/upload_part_finish"), &fin)
                .await?;
            debug!(part = idx, bytes = end - start, "分片上传完成");
        }
        let merge = serde_json::json!({
            "file_type": file_type,
            "srv_send_msg": false,
            "upload_id": upload_id,
        });
        let resp = self
            .post_media_json(&format!("{base}/files"), &merge)
            .await?;
        Self::extract_file_info(resp)
    }

    /// 带鉴权的 JSON POST（素材管理专用，返回原始 Value 以适配异构响应）。
    async fn post_media_json(
        &self,
        path: &str,
        body: &serde_json::Value,
    ) -> Result<serde_json::Value, String> {
        let auth = self.auth_header().await?;
        let resp = self
            .http
            .post(format!("{}{path}", self.base))
            .header("Authorization", auth)
            .json(body)
            .send()
            .await
            .map_err(|e| format!("POST {path} 网络失败: {e}"))?;
        let status = resp.status();
        let v: serde_json::Value = resp
            .json()
            .await
            .map_err(|e| format!("POST {path} 解析失败({status}): {e}"))?;
        if let Some(code) = v.get("code").and_then(|c| c.as_i64())
            && code != 0
        {
            let msg = v.get("message").and_then(|m| m.as_str()).unwrap_or("");
            warn!(%status, code, message = msg, path, "QQ 素材接口失败");
            if msg.contains("token") || msg.contains("鉴权") {
                self.token.invalidate();
            }
            return Err(format!("QQ media code={code} message={msg}"));
        }
        debug!(path, status = %status, "素材 JSON 完成");
        Ok(v)
    }

    /// 带鉴权的 multipart POST（二进制直传）。
    async fn post_media_multipart(
        &self,
        path: &str,
        form: reqwest::multipart::Form,
    ) -> Result<serde_json::Value, String> {
        let auth = self.auth_header().await?;
        let resp = self
            .http
            .post(format!("{}{path}", self.base))
            .header("Authorization", auth)
            .multipart(form)
            .send()
            .await
            .map_err(|e| format!("POST {path} 网络失败: {e}"))?;
        let status = resp.status();
        let v: serde_json::Value = resp
            .json()
            .await
            .map_err(|e| format!("POST {path} 解析失败({status}): {e}"))?;
        if let Some(code) = v.get("code").and_then(|c| c.as_i64())
            && code != 0
        {
            let msg = v.get("message").and_then(|m| m.as_str()).unwrap_or("");
            warn!(%status, code, message = msg, path, "QQ 素材直传失败");
            if msg.contains("token") || msg.contains("鉴权") {
                self.token.invalidate();
            }
            return Err(format!("QQ media code={code} message={msg}"));
        }
        debug!(path, status = %status, "素材直传完成");
        Ok(v)
    }

    /// part.block_size 兼容字符串/数字两种编码。
    fn part_block_size(pv: &serde_json::Value) -> Option<usize> {
        pv.get("block_size")
            .and_then(|v| v.as_str())
            .and_then(|s| s.parse().ok())
            .or_else(|| {
                pv.get("block_size")
                    .and_then(|v| v.as_u64())
                    .map(|n| n as usize)
            })
    }

    /// /files 响应提取 file_info（兼容字符串与嵌套对象两种编码）。
    fn extract_file_info(v: serde_json::Value) -> Result<String, String> {
        if let Some(s) = v.get("file_info").and_then(|f| f.as_str()) {
            return Ok(s.to_string());
        }
        if let Some(s) = v.pointer("/file_info/file_info").and_then(|f| f.as_str()) {
            return Ok(s.to_string());
        }
        Err(format!(
            "上传响应缺 file_info: {}",
            serde_json::to_string(&v).unwrap_or_default()
        ))
    }

    fn hex_lower(d: &[u8]) -> String {
        d.iter().map(|b| format!("{b:02x}")).collect()
    }

    /// 单聊消息发送。
    pub async fn send_c2c(&self, user_openid: &str, msg: &SendMsg) -> Result<SendResp, String> {
        self.send(&format!("/v2/users/{user_openid}/messages"), msg)
            .await
    }

    /// 流式单聊消息分片（官方 /stream_messages，50 QPS）。
    /// body 需含 input_mode/input_state/index/content_type/content_raw/msg_id/msg_seq，
    /// 首片不带 stream_msg_id（服务端生成，从响应 id 取回），续片与结束片必须携带。
    pub async fn stream_c2c(
        &self,
        user_openid: &str,
        body: &serde_json::Value,
    ) -> Result<SendResp, String> {
        self.send_json(&format!("/v2/users/{user_openid}/stream_messages"), body)
            .await
    }

    /// 撤回单聊消息（发出 2 分钟内有效，10 QPS）。
    pub async fn recall_c2c(&self, user_openid: &str, message_id: &str) -> Result<(), String> {
        self.delete_req(&format!("/v2/users/{user_openid}/messages/{message_id}"))
            .await
    }

    /// 撤回群聊消息（同 2 分钟限制）。
    pub async fn recall_group(&self, group_openid: &str, message_id: &str) -> Result<(), String> {
        self.delete_req(&format!("/v2/groups/{group_openid}/messages/{message_id}"))
            .await
    }

    /// 单聊流式整段回复：把全文按 ~500 字符分片以打字机效果发出（单聊专用）。
    /// replace 模式：每片 content_raw 为截至当前的全量正文；最后一片 input_state=10。
    /// 任一分片失败即整体失败，调用方可回退普通发送。
    pub async fn stream_c2c_text(
        &self,
        user_openid: &str,
        msg_id: &str,
        text: &str,
    ) -> Result<(), String> {
        use std::sync::atomic::{AtomicU32, Ordering};
        static STREAM_SEQ: AtomicU32 = AtomicU32::new(0);
        let chars: Vec<char> = text.chars().collect();
        let slice = 500usize;
        let total = chars.len().div_ceil(slice);
        let mut stream_msg_id = String::new();
        for i in 0..total {
            let shown: String = chars[..((i + 1) * slice).min(chars.len())].iter().collect();
            let mut body = serde_json::json!({
                "input_mode": "replace",
                "input_state": if i + 1 == total { 10 } else { 1 },
                "index": i,
                "content_type": "text",
                "content_raw": shown,
                "msg_id": msg_id,
                "msg_seq": STREAM_SEQ.fetch_add(1, Ordering::Relaxed) + 1,
            });
            if !stream_msg_id.is_empty() {
                body["stream_msg_id"] = serde_json::Value::String(stream_msg_id.clone());
            }
            let resp = self.stream_c2c(user_openid, &body).await?;
            if stream_msg_id.is_empty() {
                stream_msg_id = resp.id;
            }
            if i + 1 < total {
                tokio::time::sleep(Duration::from_millis(300)).await;
            }
        }
        Ok(())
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

    /// 任意 JSON body 的 POST（流式消息等非 SendMsg 结构复用 send 的日志/鉴权/错误路径）。
    /// 通用文件下载（入站附件/出站 URL 媒体）：UA、大小上限、返回字节与 content-type。
    /// SSRF 校验由调用方（guard::check_http_url）负责。
    pub async fn download_file(
        &self,
        url: &str,
        max_bytes: u64,
    ) -> Result<(Vec<u8>, String), String> {
        let resp = self
            .http
            .get(url)
            .header("User-Agent", "minibot/0.1")
            .timeout(std::time::Duration::from_secs(60))
            .send()
            .await
            .map_err(|e| format!("下载失败: {e}"))?;
        let status = resp.status();
        if status != reqwest::StatusCode::OK {
            return Err(format!("下载失败 status={status}"));
        }
        let ctype = resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        if let Some(len) = resp.content_length()
            && len > max_bytes
        {
            return Err(format!("文件超过上限 {max_bytes} 字节"));
        }
        let bytes = resp.bytes().await.map_err(|e| format!("读响应失败: {e}"))?;
        if bytes.len() as u64 > max_bytes {
            return Err(format!("文件超过上限 {max_bytes} 字节"));
        }
        Ok((bytes.to_vec(), ctype))
    }

    /// 互动事件响应：收到 INTERACTION_CREATE 后回应，告知 QQ 后台已收到。
    /// 仅 type=11（消息按钮）/12（快捷菜单）必须回应，否则客户端一直 loading；
    /// 同一 interaction_id 只能回应一次，code=0 成功。
    pub async fn respond_interaction(&self, interaction_id: &str, code: i64) -> Result<(), String> {
        let auth = self.auth_header().await?;
        let path = format!("/interactions/{interaction_id}");
        let t0 = std::time::Instant::now();
        debug!("PUT {path} code={code}");
        let resp = self
            .http
            .put(format!("{}{path}", self.base))
            .header("Authorization", auth)
            .json(&serde_json::json!({ "code": code }))
            .send()
            .await
            .map_err(|e| format!("PUT {path} 网络失败: {e}"))?;
        let status = resp.status();
        let parsed: SendResp = resp.json().await.unwrap_or(SendResp::default());
        debug!(
            path, status = %status, code = parsed.code, ms = t0.elapsed().as_millis(),
            "PUT {path} 响应: {}", parsed.message
        );
        if parsed.code != 0 {
            if parsed.message.contains("token") || parsed.message.contains("鉴权") {
                self.token.invalidate();
            }
            return Err(format!(
                "interaction respond code={} message={}",
                parsed.code, parsed.message
            ));
        }
        Ok(())
    }

    async fn send_json(&self, path: &str, body: &serde_json::Value) -> Result<SendResp, String> {
        let auth = self.auth_header().await?;
        let req_body = serde_json::to_string(body).unwrap_or_default();
        debug!(path, body = %crate::logging::truncate(&req_body, 400), "POST {path} 请求");
        let t0 = std::time::Instant::now();
        let resp = self
            .http
            .post(format!("{}{path}", self.base))
            .header("Authorization", auth)
            .json(body)
            .send()
            .await
            .map_err(|e| format!("POST {path} 网络失败: {e}"))?;
        let status = resp.status();
        let parsed: SendResp = resp
            .json()
            .await
            .map_err(|e| format!("POST {path} 解析失败({status}): {e}"))?;
        debug!(
            path, status = %status, code = parsed.code, ms = t0.elapsed().as_millis(),
            id = %parsed.id, "POST {path} 响应: {}", parsed.message
        );
        if parsed.code != 0 {
            warn!(%status, code = parsed.code, %parsed.message, path, req = %crate::logging::truncate(&req_body, 400), "QQ 发送失败");
            if parsed.message.contains("token") || parsed.message.contains("鉴权") {
                self.token.invalidate();
            }
            return Err(format!(
                "QQ send code={} message={}",
                parsed.code, parsed.message
            ));
        }
        Ok(parsed)
    }

    /// DELETE 请求（撤回消息）。
    async fn delete_req(&self, path: &str) -> Result<(), String> {
        let auth = self.auth_header().await?;
        let t0 = std::time::Instant::now();
        debug!("DELETE {path}");
        let resp = self
            .http
            .delete(format!("{}{path}", self.base))
            .header("Authorization", auth)
            .send()
            .await
            .map_err(|e| format!("DELETE {path} 网络失败: {e}"))?;
        let status = resp.status();
        // 官方文档：响应无 body；解析容错（空 body 直接成功）
        let parsed: SendResp = resp.json().await.unwrap_or(SendResp::default());
        debug!(
            path, status = %status, code = parsed.code, ms = t0.elapsed().as_millis(),
            "DELETE {path} 响应: {}", parsed.message
        );
        if parsed.code != 0 {
            warn!(%status, code = parsed.code, %parsed.message, path, "QQ 撤回失败");
            if parsed.message.contains("token") || parsed.message.contains("鉴权") {
                self.token.invalidate();
            }
            return Err(format!(
                "QQ recall code={} message={}",
                parsed.code, parsed.message
            ));
        }
        Ok(())
    }
}
