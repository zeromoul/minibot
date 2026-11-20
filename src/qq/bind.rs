//! QQ 机器人扫码绑定（对齐 openclaw-qqbot / qqbot-connector 的 q.qq.com/lite 协议）。
//!
//! 协议（逆向自 @tencent-connect/qqbot-connector 1.2.0，端点与字段逐一对应）：
//! 1. POST https://q.qq.com/lite/create_bind_task  body {"key": base64(32 随机字节)}
//!    → {retcode:0, data:{task_id}}
//! 2. 二维码 URL = https://q.qq.com/qqbot/openclaw/connect.html?task_id=...&source=...&_wv=2
//!    （终端打印二维码，手机 QQ 扫码）
//! 3. 每 2s POST https://q.qq.com/lite/poll_bind_result  body {"task_id": ...}
//!    → data:{status:0 NONE|1 PENDING|2 COMPLETED|3 EXPIRED,
//!    bot_appid, bot_encrypt_secret, user_openid}
//! 4. bot_encrypt_secret（base64）= AES-256-GCM 密文，key=第 1 步的 32 字节：
//!    前 12 字节 nonce，末 16 字节 tag，中间为密文 → utf8 明文即 AppSecret。
//! 5. EXPIRED → 回到第 1 步刷新二维码，直到 COMPLETED。

use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use rand::RngCore;
use serde_json::json;
use tracing::{debug, info};

use crate::error::{AppError, AppResult};

const HOST: &str = "q.qq.com";
const POLL_INTERVAL_MS: u64 = 2000;
const HTTP_TIMEOUT_MS: u64 = 10000;

#[derive(Debug, Clone)]
pub struct BindCredentials {
    pub app_id: String,
    pub app_secret: String,
    pub user_openid: Option<String>,
}

struct BindTask {
    task_id: String,
    /// 32 字节 AES 密钥（仅内存，不落盘）
    key: [u8; 32],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BindStatus {
    None,
    Pending,
    Completed,
    Expired,
}

fn http_client() -> AppResult<reqwest::Client> {
    reqwest::Client::builder()
        .timeout(std::time::Duration::from_millis(HTTP_TIMEOUT_MS))
        .build()
        .map_err(|e| AppError::io_msg(format!("http client: {e}")))
}

async fn post_json(
    http: &reqwest::Client,
    url: &str,
    body: serde_json::Value,
) -> AppResult<serde_json::Value> {
    let resp = http
        .post(url)
        .json(&body)
        .header("Content-Type", "application/json")
        .header("Accept", "application/json")
        .send()
        .await
        .map_err(|e| AppError::io_msg(format!("{url}: {e}")))?;
    let status = resp.status();
    let text = resp
        .text()
        .await
        .map_err(|e| AppError::io_msg(format!("{url} read body: {e}")))?;
    if !status.is_success() {
        return Err(AppError::io_msg(format!(
            "HTTP {status} from {url}: {}",
            crate::logging::truncate(&text, 300)
        )));
    }
    serde_json::from_str(&text).map_err(|e| AppError::io_msg(format!("{url} parse: {e}")))
}

/// 第 1 步：创建绑定任务，返回 task_id + 内存密钥。
async fn create_bind_task(http: &reqwest::Client) -> AppResult<BindTask> {
    let mut key = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut key);
    let url = format!("https://{HOST}/lite/create_bind_task");
    let v = post_json(http, &url, json!({"key": B64.encode(key)})).await?;
    if v.get("retcode").and_then(|r| r.as_i64()) != Some(0) {
        let msg = v.get("msg").and_then(|m| m.as_str()).unwrap_or("unknown");
        return Err(AppError::io_msg(format!("create_bind_task failed: {msg}")));
    }
    let task_id = v
        .pointer("/data/task_id")
        .and_then(|t| t.as_str())
        .ok_or_else(|| AppError::io_msg("create_bind_task: missing data.task_id"))?
        .to_string();
    debug!(task_id = %task_id, "绑定任务已创建");
    Ok(BindTask { task_id, key })
}

/// 第 2 步：扫码页 URL（二维码内容）。
pub fn connect_url(task_id: &str) -> String {
    format!("https://{HOST}/qqbot/openclaw/connect.html?task_id={task_id}&source=minibot&_wv=2")
}

/// 第 3 步：轮询绑定结果。
async fn poll_bind_result(http: &reqwest::Client, task_id: &str) -> AppResult<PollResult> {
    let url = format!("https://{HOST}/lite/poll_bind_result");
    let v = post_json(http, &url, json!({"task_id": task_id})).await?;
    if v.get("retcode").and_then(|r| r.as_i64()) != Some(0) {
        let msg = v.get("msg").and_then(|m| m.as_str()).unwrap_or("unknown");
        return Err(AppError::io_msg(format!("poll_bind_result failed: {msg}")));
    }
    let status_code = v
        .pointer("/data/status")
        .and_then(|s| s.as_i64())
        .unwrap_or(0);
    let status = match status_code {
        1 => BindStatus::Pending,
        2 => BindStatus::Completed,
        3 => BindStatus::Expired,
        _ => BindStatus::None,
    };
    Ok(PollResult {
        status,
        bot_app_id: v
            .pointer("/data/bot_appid")
            .and_then(|s| s.as_str())
            .unwrap_or("")
            .to_string(),
        bot_encrypt_secret: v
            .pointer("/data/bot_encrypt_secret")
            .and_then(|s| s.as_str())
            .unwrap_or("")
            .to_string(),
        user_openid: v
            .pointer("/data/user_openid")
            .and_then(|s| s.as_str())
            .map(|s| s.to_string()),
    })
}

#[derive(Debug)]
struct PollResult {
    status: BindStatus,
    bot_app_id: String,
    bot_encrypt_secret: String,
    user_openid: Option<String>,
}

/// 第 4 步：AES-256-GCM 解密 AppSecret（nonce 12B 前缀 + tag 16B 后缀）。
pub fn decrypt_secret(encrypt_secret_b64: &str, key: &[u8; 32]) -> AppResult<String> {
    use aes_gcm::aead::{Aead, Payload};
    use aes_gcm::{Aes256Gcm, KeyInit, Nonce};

    let data = B64
        .decode(encrypt_secret_b64)
        .map_err(|e| AppError::io_msg(format!("secret b64 decode: {e}")))?;
    if data.len() < 12 + 16 {
        return Err(AppError::io_msg("secret too short"));
    }
    // wire = nonce(12B) || ct || tag(16B)。aes-gcm crate 的 decrypt 期望 msg 末尾自带 tag。
    let (nonce, rest) = data.split_at(12);
    let nonce_arr: [u8; 12] = nonce.try_into().map_err(|_| AppError::io_msg("nonce"))?;
    let cipher = Aes256Gcm::new(key.into());
    let pt = cipher
        .decrypt(
            Nonce::from_slice(&nonce_arr),
            Payload {
                msg: rest,
                aad: b"",
            },
        )
        .map_err(|_| AppError::io_msg("secret decrypt failed（key 不匹配或密文损坏）"))?;
    String::from_utf8(pt).map_err(|e| AppError::io_msg(format!("secret utf8: {e}")))
}

/// 终端二维码渲染（unicode 半块；深色终端若反色，请换浅色背景看）。
fn print_qr(url: &str) {
    use qrcode::render::unicode::Dense1x2;
    use qrcode::{EcLevel, QrCode};
    match QrCode::with_error_correction_level(url.as_bytes(), EcLevel::L) {
        Ok(code) => {
            let img = code
                .render::<Dense1x2>()
                .dark_color(Dense1x2::Light)
                .light_color(Dense1x2::Dark)
                .quiet_zone(true)
                .module_dimensions(2, 1)
                .build();
            println!("{img}");
        }
        Err(e) => println!("（二维码渲染失败: {e}，请直接打开下方链接）"),
    }
}

/// 完整扫码绑定流程：打印二维码 → 轮询 → 解密 → 返回凭据。
/// 过期自动刷新；Ctrl-C 由外层统一处理。
pub async fn run_bind() -> AppResult<BindCredentials> {
    let http = http_client()?;
    loop {
        let task = create_bind_task(&http).await?;
        let url = connect_url(&task.task_id);
        println!();
        println!("════════ minibot QQ 扫码绑定 ════════");
        println!("用手机 QQ 扫描下方二维码（或打开链接），扫码即完成机器人绑定：");
        print_qr(&url);
        println!("链接（手机 QQ 内打开亦可）：{url}");
        println!("等待扫码中（每 2s 轮询，二维码过期自动刷新）……");
        loop {
            tokio::time::sleep(std::time::Duration::from_millis(POLL_INTERVAL_MS)).await;
            let r = match poll_bind_result(&http, &task.task_id).await {
                Ok(r) => r,
                Err(e) => {
                    debug!("poll error: {e}（网络抖动，继续轮询）");
                    continue;
                }
            };
            match r.status {
                BindStatus::Completed => {
                    let app_secret = decrypt_secret(&r.bot_encrypt_secret, &task.key)?;
                    let creds = BindCredentials {
                        app_id: r.bot_app_id.clone(),
                        app_secret,
                        user_openid: r.user_openid.clone(),
                    };
                    info!(app_id = %creds.app_id, "扫码绑定成功");
                    return Ok(creds);
                }
                BindStatus::Expired => {
                    println!("二维码已过期，正在刷新……");
                    break;
                }
                _ => {} // None / Pending：继续等
            }
        }
    }
}

/// 把凭据写回 config.toml 的 [qq] 段：逐行替换 app_id/app_secret 行，缺行则在 [qq] 段内补插。
/// 文件不存在则生成最小模板。返回写入的文件路径。
/// 扫码完成后写回凭据，并把扫码人（QQ 官方 poll 返回的 user_openid）自动登记为
/// admin_openids——openclaw 同款语义：谁扫码谁就是机器人属主，无需手动填。
pub fn save_credentials(
    path: &str,
    app_id: &str,
    app_secret: &str,
    user_openid: Option<&str>,
) -> AppResult<String> {
    use std::io::Write;
    let mut lines: Vec<String> = match std::fs::read_to_string(path) {
        Ok(s) => s.lines().map(|l| l.to_string()).collect(),
        Err(_) => {
            let mut v = vec![
                "# minibot 配置（扫码绑定自动写入 [qq] 段）".into(),
                "[qq]".into(),
                format!("app_id = \"{app_id}\""),
                format!("app_secret = \"{app_secret}\""),
                "sandbox = true".into(),
                "".into(),
                "[llm]".into(),
            ];
            if let Some(oid) = user_openid {
                v.push("".into());
                v.push("[guard]".into());
                v.push(format!("admin_openids = [\"{oid}\"]"));
            }
            let mut f = std::fs::File::create(path)
                .map_err(|e| AppError::io_msg(format!("{path}: {e}")))?;
            for l in &v {
                writeln!(f, "{l}").map_err(|e| AppError::io_msg(format!("{path}: {e}")))?;
            }
            return Ok(path.to_string());
        }
    };

    let mut qq_start = lines.iter().position(|l| l.trim() == "[qq]");
    if qq_start.is_none() {
        // 没有该文件 → 追加模板
        // 重写为完整模板
        lines = vec![
            "# minibot 配置（扫码绑定自动写入 [qq] 段）".into(),
            "[qq]".into(),
            format!("app_id = \"{app_id}\""),
            format!("app_secret = \"{app_secret}\""),
            "sandbox = true".into(),
            "".into(),
            "[llm]".into(),
        ];
        let mut f =
            std::fs::File::create(path).map_err(|e| AppError::io_msg(format!("{path}: {e}")))?;
        for l in &lines {
            writeln!(f, "{l}").map_err(|e| AppError::io_msg(format!("{path}: {e}")))?;
        }
        return Ok(path.to_string());
    }
    let start = qq_start.unwrap();

    // [qq] 段边界：到下一个 [section] 或 EOF
    let end = lines[start + 1..]
        .iter()
        .position(|l| l.trim_start().starts_with('['))
        .map(|p| start + 1 + p)
        .unwrap_or(lines.len());

    let mut replaced_id = false;
    let mut replaced_secret = false;
    for l in lines[start..end].iter_mut() {
        let t = l.trim_start();
        if t.starts_with("app_id") && (t.contains('=') || t.starts_with('#')) {
            *l = format!("app_id = \"{app_id}\"");
            replaced_id = true;
        } else if t.starts_with("app_secret") && (t.contains('=') || t.starts_with('#')) {
            *l = format!("app_secret = \"{app_secret}\"");
            replaced_secret = true;
        }
    }
    if !replaced_id {
        lines.insert(end, format!("app_id = \"{app_id}\""));
    }
    if !replaced_secret {
        lines.insert(end, format!("app_secret = \"{app_secret}\""));
    }
    let _ = qq_start.take();

    // 扫码人自动登记为管理员（openclaw 语义：谁扫码谁是属主）
    if let Some(oid) = user_openid {
        match lines.iter().position(|l| l.trim() == "[guard]") {
            Some(gs) => {
                let ge = lines[gs + 1..]
                    .iter()
                    .position(|l| l.trim_start().starts_with('['))
                    .map(|p| gs + 1 + p)
                    .unwrap_or(lines.len());
                match lines[gs..ge]
                    .iter_mut()
                    .find(|l| l.trim_start().starts_with("admin_openids"))
                {
                    Some(l) => {
                        if !l.contains(oid)
                            && let (Some(open), Some(close)) = (l.find('['), l.find(']'))
                        {
                            let inner = l[open + 1..close].trim().to_string();
                            let new_inner = if inner.is_empty() {
                                format!("\"{oid}\"")
                            } else {
                                format!("{inner}, \"{oid}\"")
                            };
                            *l = format!("{}[{}]{}", &l[..open], new_inner, &l[close + 1..]);
                        }
                    }
                    None => lines.insert(ge, format!("admin_openids = [\"{oid}\"]")),
                }
            }
            None => {
                lines.push("".into());
                lines.push("[guard]".into());
                lines.push(format!("admin_openids = [\"{oid}\"]"));
            }
        }
    }

    let mut f =
        std::fs::File::create(path).map_err(|e| AppError::io_msg(format!("{path}: {e}")))?;
    for l in &lines {
        writeln!(f, "{l}").map_err(|e| AppError::io_msg(format!("{path}: {e}")))?;
    }
    Ok(path.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn connect_url_shape() {
        let u = connect_url("TASK123");
        assert!(u.starts_with(
            "https://q.qq.com/qqbot/openclaw/connect.html?task_id=TASK123&source=minibot&_wv=2"
        ));
    }

    #[test]
    fn decrypt_roundtrip() {
        use aes_gcm::aead::{Aead, Payload};
        use aes_gcm::{Aes256Gcm, KeyInit, Nonce};
        let key = [7u8; 32];
        let mut nonce = [0u8; 12];
        rand::thread_rng().fill_bytes(&mut nonce);
        let cipher = Aes256Gcm::new((&key).into());
        let ct = cipher
            .encrypt(
                Nonce::from_slice(&nonce),
                Payload {
                    msg: b"my-secret-123",
                    aad: b"",
                },
            )
            .unwrap();
        // 按 wire 格式拼回：nonce + ct + tag（aes-gcm encrypt 的密文已带 tag 后缀）
        let mut wire = Vec::new();
        wire.extend_from_slice(&nonce);
        wire.extend_from_slice(&ct);
        let b64 = B64.encode(&wire);
        let out = decrypt_secret(&b64, &key).unwrap();
        assert_eq!(out, "my-secret-123");
    }

    #[test]
    fn save_credentials_fills_admin_openid() {
        use crate::testutil::tmp_path;
        let ps = tmp_path("bind-admin");
        // 场景 A：已有 [guard] admin_openids 行 → 追加
        std::fs::write(
            &ps,
            "[qq]\napp_id = \"OLD\"\n\n[guard]\nadmin_openids = []\n",
        )
        .unwrap();
        save_credentials(ps.to_str().unwrap(), "APP3", "SEC3", Some("OID-SCAN")).unwrap();
        let s = std::fs::read_to_string(&ps).unwrap();
        assert!(
            s.contains("admin_openids = [\"OID-SCAN\"]"),
            "追加失败: {s}"
        );
        assert!(s.contains("app_id = \"APP3\""));
        // 幂等：重复扫码不重复登记
        save_credentials(ps.to_str().unwrap(), "APP3", "SEC3", Some("OID-SCAN")).unwrap();
        let s2 = std::fs::read_to_string(&ps).unwrap();
        assert_eq!(s2.matches("OID-SCAN").count(), 1);
        // 场景 B：无 [guard] 段 → 追加段
        std::fs::write(&ps, "[qq]\napp_id = \"OLD\"\n").unwrap();
        save_credentials(ps.to_str().unwrap(), "APP4", "SEC4", Some("OID-2")).unwrap();
        let s3 = std::fs::read_to_string(&ps).unwrap();
        assert!(s3.contains("[guard]"), "缺 guard 段: {s3}");
        assert!(s3.contains("admin_openids = [\"OID-2\"]"));
        let _ = std::fs::remove_file(&ps);
    }

    #[test]
    fn save_credentials_creates_and_edits() {
        let p = std::env::temp_dir().join(format!(
            "minibot_cfg_test_{}.toml",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let ps = p.to_string_lossy().to_string();
        // 1) 创建模板
        save_credentials(&ps, "APP1", "SEC1", None).unwrap();
        let text = std::fs::read_to_string(&ps).unwrap();
        assert!(text.contains("app_id = \"APP1\""));
        assert!(text.contains("app_secret = \"SEC1\""));
        // 2) 二次写入替换
        save_credentials(&ps, "APP2", "SEC2", None).unwrap();
        let text = std::fs::read_to_string(&ps).unwrap();
        assert!(text.contains("app_id = \"APP2\""));
        assert!(text.contains("app_secret = \"SEC2\""));
        assert!(!text.contains("APP1"));
        let _ = std::fs::remove_file(&p);
    }
}
