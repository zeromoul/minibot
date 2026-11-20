//! QQ 网关通用 payload：{ id, op, s, t, d }
//! op: 0 Dispatch / 1 Heartbeat / 2 Identify / 6 Resume / 7 Reconnect /
//!     9 Invalid Session / 10 Hello / 11 Heartbeat ACK
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Deserialize)]
pub struct Payload {
    #[serde(default)]
    pub id: String,
    pub op: i64,
    #[serde(default)]
    pub s: Option<i64>,
    #[serde(default)]
    pub t: Option<String>,
    #[serde(default)]
    pub d: serde_json::Value,
}

#[derive(Debug, Clone, Serialize)]
pub struct IdentifyD {
    pub token: String,
    pub intents: u32,
    pub shard: [u32; 2],
    #[serde(skip_serializing_if = "Option::is_none")]
    pub properties: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ResumeD {
    pub token: String,
    pub session_id: String,
    pub seq: i64,
}

pub const OP_DISPATCH: i64 = 0;
pub const OP_HEARTBEAT: i64 = 1;
pub const OP_IDENTIFY: i64 = 2;
pub const OP_RESUME: i64 = 6;
pub const OP_RECONNECT: i64 = 7;
pub const OP_INVALID_SESSION: i64 = 9;
pub const OP_HELLO: i64 = 10;
pub const OP_HEARTBEAT_ACK: i64 = 11;
