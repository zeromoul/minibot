//! QQ 出站发送（v2/groups|v2/users messages）：msg_seq 全局递增去重、markdown 开关、可选 keyboard。
//!
//! 从 `runtime.rs` 迁出（原 :1627-1690）；重试/流式等策略仍在上层 runtime。

use crate::error::{AppError, AppResult};
use crate::qq::api::{QqApi, SendMsg};

/// `[qq] msg_format` 是否要求 markdown 消息（`msg_type=2`，正文放 markdown.content）。
pub fn markdown_enabled(cfg: &crate::config::Config) -> bool {
    cfg.qq.msg_format.eq_ignore_ascii_case("markdown")
}

/// 全局发送序号：QQ 按 msg_id+msg_seq 去重，所有发送统一递增避免撞号。
static SEND_SEQ: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// 取下一个 msg_seq（媒体发送与文本发送共用同一序号源）。
pub(crate) fn next_seq() -> u32 {
    SEND_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1
}

/// 单次发送（无重试）：reply 的重试层与 confirm 提示共用。
pub async fn send_once(
    api: &QqApi,
    conv_id: &str,
    msg_id: &str,
    seg: &str,
    use_markdown: bool,
) -> AppResult<()> {
    send_with_keyboard(api, conv_id, msg_id, seg, use_markdown, None).await
}

/// 带可选 keyboard 的单次发送（确认卡片用；无 keyboard 时退化为纯文本）。
pub async fn send_with_keyboard(
    api: &QqApi,
    conv_id: &str,
    msg_id: &str,
    seg: &str,
    use_markdown: bool,
    keyboard: Option<&serde_json::Value>,
) -> AppResult<()> {
    use std::sync::atomic::Ordering;
    let passive = !msg_id.is_empty();
    let seq = SEND_SEQ.fetch_add(1, Ordering::Relaxed) + 1;
    // nanobot 同款：markdown 开关是部署者配置（[qq] msg_format），模型无感；
    // msg_type=2 时正文放 markdown.content，content 必须为空。
    let msg = if use_markdown {
        SendMsg {
            msg_type: 2,
            content: None,
            markdown: Some(serde_json::json!({"content": seg})),
            msg_id: passive.then(|| msg_id.to_string()),
            msg_seq: Some(seq),
            media: None,
            keyboard: keyboard.cloned(),
        }
    } else {
        SendMsg {
            msg_type: 0,
            content: Some(seg.to_string()),
            msg_id: passive.then(|| msg_id.to_string()),
            msg_seq: Some(seq),
            media: None,
            markdown: None,
            keyboard: keyboard.cloned(),
        }
    };
    let res = if let Some(target) = conv_id.strip_prefix("group:") {
        api.send_group(target, &msg).await
    } else if let Some(target) = conv_id.strip_prefix("c2c:") {
        api.send_c2c(target, &msg).await
    } else {
        return Err(AppError::Config(format!("未知会话前缀: {conv_id}")));
    };
    res.map(|_| ())
        .map_err(|e| AppError::QqApi(format!("发送失败: {e}")))
}
#[cfg(test)]
mod tests {
    use super::*;

    /// `[qq] msg_format` 的判定是纯函数，所有出站文本共用它。
    #[test]
    fn markdown_flag_follows_config() {
        let mut cfg = crate::config::Config::default();
        cfg.qq.msg_format = "plain".into();
        assert!(!markdown_enabled(&cfg));
        cfg.qq.msg_format = "MarkDown".into();
        assert!(markdown_enabled(&cfg), "大小写不敏感");
        cfg.qq.msg_format = String::new();
        assert!(!markdown_enabled(&cfg), "空值=纯文本");
    }
}
