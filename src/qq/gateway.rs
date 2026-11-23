//! QQ WebSocket 网关客户端（协议事实层，来自官方文档 event-emit.html）：
//! 连接 → op10 Hello(heartbeat_interval) → op2 Identify{token:"QQBot xxx", intents} →
//! op0 READY(session_id) → 周期 op1 心跳{d=最新s} → op11 ACK；
//! op7 Reconnect / 断线 → op6 Resume{token, session_id, seq} 补发遗漏 → RESUMED。
use crate::qq::api::QqApi;
use crate::qq::types::*;
use futures_util::{SinkExt, StreamExt};
use serde_json::json;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, watch};
use tokio_tungstenite::tungstenite::Message;
use tracing::{error, info, warn};

/// 下发到会话层的事件
#[derive(Debug, Clone)]
pub struct QqEvent {
    pub t: String,
    pub d: serde_json::Value,
    /// 事件 id（去重/审计用）
    pub id: String,
    /// 群/单聊事件的 msg_id（被动回复：群 60min / 单聊 5min 窗口）
    pub msg_id: String,
}

pub struct Gateway {
    api: Arc<QqApi>,
    intents: u32,
    heartbeat_ms: u64,
    /// 事件出口（会话层收）
    pub event_tx: mpsc::UnboundedSender<QqEvent>,
    stop_rx: watch::Receiver<bool>,
}

impl Gateway {
    pub fn new(
        api: Arc<QqApi>,
        intents: u32,
        heartbeat_ms: u64,
    ) -> (Self, mpsc::UnboundedReceiver<QqEvent>, watch::Sender<bool>) {
        let (tx, rx) = mpsc::unbounded_channel();
        let (stop_tx, stop_rx) = watch::channel(false);
        (
            Self {
                api,
                intents,
                heartbeat_ms,
                event_tx: tx,
                stop_rx,
            },
            rx,
            stop_tx,
        )
    }

    /// 主循环：内部自动重连，直到 stop。
    pub async fn run(&self) {
        let mut session_id: Option<String> = None;
        let mut last_seq: i64 = 0;
        loop {
            if *self.stop_rx.borrow() {
                return;
            }
            match self.connect_and_run(&mut session_id, &mut last_seq).await {
                Ok(()) => return, // stop
                Err(e) => {
                    error!("WS 断开: {e}；5s 后重连（resume={}）", session_id.is_some());
                    tokio::time::sleep(Duration::from_secs(5)).await;
                }
            }
        }
    }

    /// 单次连接生命周期：Hello → Identify/Resume → 事件流 + 心跳。返回 Err 触发外层重连。
    async fn connect_and_run(
        &self,
        session_id: &mut Option<String>,
        last_seq: &mut i64,
    ) -> Result<(), String> {
        let url = self
            .api
            .gateway_url()
            .await
            .map_err(|e| format!("取网关失败: {e}"))?;
        info!("连接 QQ 网关: {url}");
        let (ws, _resp) = tokio_tungstenite::connect_async(url.as_str())
            .await
            .map_err(|e| format!("WS 连接失败: {e}"))?;
        let (mut sink, mut stream) = ws.split();
        let mut stop_rx = self.stop_rx.clone();

        let mut hb_ms = self.heartbeat_ms;
        // 未建立会话前不能启动心跳（协议：鉴权成功后开始心跳）
        let mut hb = tokio::time::interval(Duration::from_millis(hb_ms.max(5_000)));
        hb.tick().await; // 首个 tick 立即返回，跳过
        let mut identified = false;
        let mut last_ack: Option<Instant> = None;

        loop {
            tokio::select! {
                _ = stop_rx.changed() => {
                    let _ = sink.send(Message::Close(None)).await;
                    return Ok(()); // 正常停机
                }

                _ = hb.tick(), if identified => {
                    let payload = json!({ "op": OP_HEARTBEAT, "d": last_seq });
                    if sink.send(Message::Text(payload.to_string())).await.is_err() {
                        return Err("心跳发送失败".into());
                    }
                    // 只用「距上次 ACK 超过 2 个周期」判死。绝不能用 `last_ack.is_none()`
                    // 判死——Resume 成功（RESUMED）不会重置该基准时会造成每 2 周期自断一次
                    // 的死亡循环（实测：11-22/11-23 日志里 446 + 428 次同一错误）。
                    if let Some(ack_at) = last_ack
                        && hb_watchdog_expired(ack_at, Instant::now(), hb_ms)
                    {
                        return Err("心跳连续 2 周期无 ACK".into());
                    }
                }

                msg = stream.next() => {
                    let raw = match msg {
                        Some(Ok(Message::Text(txt))) => txt,
                        Some(Ok(Message::Ping(p))) => { let _ = sink.send(Message::Pong(p)).await; continue; }
                        Some(Ok(Message::Close(c))) => return Err(format!("服务端 Close: {c:?}")),
                        Some(Err(e)) => return Err(format!("WS 错误: {e}")),
                        None => return Err("WS 流结束".into()),
                        _ => continue,
                    };
                    let payload: Payload = serde_json::from_str(&raw)
                        .map_err(|e| format!("payload 解析失败: {e}"))?;
                    match payload.op {
                        OP_HELLO => {
                            if let Some(v) = payload.d.get("heartbeat_interval").and_then(|x| x.as_u64()) {
                                hb_ms = v;
                                hb = tokio::time::interval(Duration::from_millis(hb_ms.max(5_000)));
                                hb.tick().await;
                            }
                            // Hello 之后立刻鉴权：有会话则 Resume，否则 Identify
                            let token = self.api_token_with_prefix().await?;
                            let auth = match session_id.as_ref() {
                                Some(sid) => json!({ "op": OP_RESUME, "d": ResumeD { token, session_id: sid.clone(), seq: *last_seq } }),
                                None => json!({ "op": OP_IDENTIFY, "d": IdentifyD {
                                    token, intents: self.intents, shard: [0, 1],
                                    properties: Some(json!({ "$os": "windows", "$browser": "minibot", "$device": "minibot" })),
                                } }),
                            };
                            sink.send(Message::Text(auth.to_string())).await.map_err(|e| format!("鉴权发送失败: {e}"))?;
                            identified = true;
                            info!("已发送 {}（intents=0x{:x}）", if session_id.is_some() { "Resume" } else { "Identify" }, self.intents);
                        }
                        OP_DISPATCH => {
                            if let Some(s) = payload.s { *last_seq = s; }
                            let t = payload.t.clone().unwrap_or_default();
                            match t.as_str() {
                                "READY" => {
                                    *session_id = payload.d.get("session_id").and_then(|x| x.as_str()).map(|s| s.to_string());
                                    last_ack = Some(Instant::now());
                                    info!(session = session_id.as_deref().unwrap_or(""), "READY，会话已建立");
                                }
                                "RESUMED" => {
                                    // 续连后必须重置 ACK 基准，否则下一次心跳 tick 就判死
                                    last_ack = Some(Instant::now());
                                    info!("RESUMED，事件补发完成");
                                }
                                "" => { warn!("op0 空 t：{raw:.200}"); }
                                _ => {
                                    let msg_id = payload.d.get("msg_id").and_then(|x| x.as_str()).unwrap_or("").to_string();
                                    let ev = QqEvent { t: t.clone(), d: payload.d.clone(), id: payload.id.clone(), msg_id };
                                    if self.event_tx.send(ev).is_err() {
                                        return Err("事件接收端已关闭".into());
                                    }
                                }
                            }
                        }
                        OP_HEARTBEAT_ACK => { last_ack = Some(Instant::now()); }
                        OP_RECONNECT => {
                            info!("服务端要求重连（op7），保留会话走 Resume");
                            return Err("op7 reconnect".into());
                        }
                        OP_INVALID_SESSION => {
                            warn!("op9 Invalid Session，放弃会话走全新 Identify");
                            *session_id = None;
                            return Err("op9 invalid session".into());
                        }
                        other => { warn!("未知 op={other}：{raw:.200}"); }
                    }
                }
            }
        }
    }

    /// 网关 token 与 REST 同源：QQBot {access_token}
    async fn api_token_with_prefix(&self) -> Result<String, String> {
        Ok(format!("QQBot {}", self.api_token_raw().await?))
    }
}

/// 心跳看门狗：距上次 ACK 超过 2 个心跳周期即判定断连。
fn hb_watchdog_expired(ack_at: Instant, now: Instant, hb_ms: u64) -> bool {
    now.duration_since(ack_at) > Duration::from_millis(hb_ms * 2)
}

impl Gateway {
    async fn api_token_raw(&self) -> Result<String, String> {
        // QqApi 内部持有 TokenManager；这里借道 gateway_url 的同一鉴权路径
        self.api.token_string().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn watchdog_only_expires_after_two_periods() {
        let now = Instant::now();
        let hb_ms = 10_000;
        // 一个周期内：健康
        assert!(!hb_watchdog_expired(
            now - Duration::from_millis(9_000),
            now,
            hb_ms
        ));
        // 刚过两个周期：判死
        assert!(hb_watchdog_expired(
            now - Duration::from_millis(20_500),
            now,
            hb_ms
        ));
    }

    #[test]
    fn resumed_arms_ack_baseline() {
        // 回归：Resume 成功后基准必须存在，watchdog 不能因「从未 ACK」立即判死。
        // 这里用纯函数语义证明：基准存在时 2 周期内不会触发。
        let now = Instant::now();
        let armed = now; // RESUMED 时刻
        assert!(!hb_watchdog_expired(armed, now, 40_000));
    }
}
