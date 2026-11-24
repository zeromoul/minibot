//! QQ 媒体：素材 file_type 嗅探、文件名消毒、扩展名推断、上传发送（msg_type=7）、附件落盘。
//!
//! 从 `runtime.rs` 迁出（原 :1297-1360、:1717-1824、:1691-1740）；调用方为 runtime 与 send_file 工具。

use serde_json::json;
use tracing::{info, warn};

use crate::error::{AppError, AppResult};
use crate::guard::Verdict;
use crate::qq::api::{MediaSrc, QqApi, SendMsg};
use crate::store::db::Db;

/// 按扩展名嗅探 QQ 素材 file_type：1 图片 / 2 视频 / 3 语音 / 4 其他文件。
fn sniff_file_type(src: &str) -> u32 {
    let lower = src.to_ascii_lowercase();
    if ["jpg", "jpeg", "png", "bmp", "webp"]
        .iter()
        .any(|e| lower.ends_with(e))
    {
        1
    } else if ["mp4", "mov", "mkv"].iter().any(|e| lower.ends_with(e)) {
        2
    } else if lower.ends_with(".silk") {
        3
    } else {
        4
    }
}

/// 附件文件名净化（nanobot 同款语义）：仅保留字母数字 . - _ ( ) [ ] 与中日文字符。
fn sanitize_filename(name: &str) -> String {
    name.chars()
        .filter(|c| c.is_alphanumeric() || "._-()[]（）【】 ".contains(*c))
        .collect::<String>()
        .trim()
        .to_string()
}

/// 从 URL 路径或 content-type 嗅探扩展名（无后缀时兜底 .bin）。
fn ext_from_url_ctype(url: &str, ctype: &str) -> String {
    let from_url = url
        .split(['?', '#'])
        .next()
        .and_then(|p| p.rsplit('/').next())
        .and_then(|f| f.rsplit_once('.'))
        .map(|(_, e)| format!(".{}", e.to_ascii_lowercase()))
        .filter(|e| e.len() <= 6 && e[1..].chars().all(|c| c.is_ascii_alphanumeric()));
    from_url.unwrap_or_else(|| {
        let c = ctype.to_lowercase();
        if c.contains("png") {
            ".png".into()
        } else if c.contains("jpeg") || c.contains("jpg") {
            ".jpg".into()
        } else if c.contains("gif") {
            ".gif".into()
        } else if c.contains("webp") {
            ".webp".into()
        } else if c.contains("pdf") {
            ".pdf".into()
        } else if c.contains("mp4") {
            ".mp4".into()
        } else {
            ".bin".into()
        }
    })
}
/// 媒体发送：url 走服务端代下载，路径走本地直传/分片，上传后 msg_type=7 发出。
/// pub(crate)：`send_file` 工具（builtin.rs）复用同一条上传链路。
pub(crate) async fn send_media(
    api: &QqApi,
    conv_id: &str,
    msg_id: &str,
    src: &str,
) -> AppResult<()> {
    let (target, is_group) = if let Some(t) = conv_id.strip_prefix("group:") {
        (t, true)
    } else if let Some(t) = conv_id.strip_prefix("c2c:") {
        (t, false)
    } else {
        return Err(AppError::Config(format!("未知会话前缀: {conv_id}")));
    };
    let media_src = if src.starts_with("http://") || src.starts_with("https://") {
        MediaSrc::Url(src.to_string())
    } else {
        if !std::path::Path::new(src).exists() {
            return Err(AppError::Io(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("文件不存在: {src}"),
            )));
        }
        MediaSrc::Path(std::path::PathBuf::from(src))
    };
    let file_type = sniff_file_type(src);
    let fi = if is_group {
        api.upload_group_file(target, file_type, media_src).await
    } else {
        api.upload_user_file(target, file_type, media_src).await
    }
    .map_err(|e| AppError::QqApi(format!("上传失败: {e}")))?;
    let passive = !msg_id.is_empty();
    let seq = crate::qq::send::next_seq();
    let msg = SendMsg {
        msg_type: 7,
        content: None,
        msg_id: passive.then(|| msg_id.to_string()),
        msg_seq: Some(seq),
        media: Some(json!({"file_info": fi})),
        markdown: None,
        keyboard: None,
    };
    let res = if is_group {
        api.send_group(target, &msg).await
    } else {
        api.send_c2c(target, &msg).await
    };
    res.map(|_| ())
        .map_err(|e| AppError::QqApi(format!("发送失败: {e}")))
}
/// 返回给 LLM 的说明行（"- {name}/saved: {path}"），失败返回 None。
pub async fn save_attachment(
    api: &QqApi,
    media_dir: &str,
    url: &str,
    filename: &str,
) -> Option<String> {
    const MAX_BYTES: u64 = 50 * 1024 * 1024;
    if !matches!(crate::guard::Guard::check_http_url(url), Verdict::Allow) {
        warn!(url = %crate::logging::truncate(url, 120), "附件 URL 未通过 SSRF 校验（跳过）");
        return None;
    }
    let (bytes, ctype) = match api.download_file(url, MAX_BYTES).await {
        Ok(v) => v,
        Err(e) => {
            warn!(url = %crate::logging::truncate(url, 120), %e, "附件下载失败（跳过）");
            return None;
        }
    };
    let safe = sanitize_filename(filename);
    let ts = Db::now_ms();
    let ext = {
        let from_name = std::path::Path::new(&safe)
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| format!(".{e}"));
        from_name.unwrap_or_else(|| ext_from_url_ctype(url, &ctype))
    };
    let name = if safe.is_empty() {
        format!("qq_file_{ts}{ext}")
    } else if std::path::Path::new(&safe).extension().is_some() {
        safe.clone()
    } else {
        format!("{safe}{ext}")
    };
    let dir = std::path::Path::new(media_dir);
    if std::fs::create_dir_all(dir).is_err() {
        warn!("附件目录创建失败: {media_dir}");
        return None;
    }
    let mut target = dir.join(&name);
    if target.exists() {
        target = dir.join(format!(
            "{}_{}{}",
            ts,
            name.rsplit_once('.').map_or(name.as_str(), |(a, _)| a),
            ext
        ));
    }
    match std::fs::write(&target, &bytes) {
        Ok(_) => {
            info!(path = %target.display(), bytes = bytes.len(), "附件已保存");
            Some(format!(
                "{}\n  saved: {}",
                if safe.is_empty() { name.clone() } else { safe },
                target.display()
            ))
        }
        Err(e) => {
            warn!(%e, "附件写盘失败");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sniff_file_types() {
        assert_eq!(sniff_file_type("a.PNG"), 1);
        assert_eq!(sniff_file_type("b.mp4"), 2);
        assert_eq!(sniff_file_type("c.silk"), 3);
        assert_eq!(sniff_file_type("d.pdf"), 4);
    }
}
