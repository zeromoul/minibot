//! MCP 工具桥接（task-2）：运行期查 McpPool 里活跃的 McpClient 调 tools/call。
//! 池由 runtime 启动时建立并保持长连接；注册侧用 `builtin::SimpleTool` 闭包捕获
//! (server, tool_name) 后调 `call_mcp_tool`，不再需要手写 struct + impl Tool 样板。
use crate::error::{AppError, AppResult};
use serde_json::Value;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tokio::sync::Mutex as AsyncMutex;

use crate::tools::mcp::McpClient;

/// Windows stdio 归一化（nanobot `_normalize_windows_stdio_command` 同款）：
/// npx/npm/pnpm/yarn/bunx 在 Windows 上是 .cmd shim，`Command::new("npx")` 直 spawn
/// 会报 program not found —— 需要经 `cmd /C` 包裹启动。
fn normalize_stdio_command(cmd: &str, args: &[String]) -> (String, Vec<String>) {
    if !cfg!(windows) {
        return (cmd.to_string(), args.to_vec());
    }
    let base = std::path::Path::new(cmd)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(cmd)
        .to_ascii_lowercase();
    if matches!(base.as_str(), "npx" | "npm" | "pnpm" | "yarn" | "bunx") {
        let mut wrapped = vec!["/C".to_string(), cmd.to_string()];
        wrapped.extend(args.iter().cloned());
        ("cmd".to_string(), wrapped)
    } else {
        (cmd.to_string(), args.to_vec())
    }
}

/// OpenAI 兼容 schema 归一化（nanobot `_normalize_schema_for_openai` 精简版）：
/// - `type` 为数组且含 `null` → 取首个非 null 类型（nullable 字段照常描述）；
/// - 非 dict 的顶层/属性值 → 兜底 `{"type":"object"}`；
/// - 递归 properties / items / additionalProperties / anyOf / oneOf / allOf。
///
/// 布尔值（如 `additionalProperties: false`）原样保留。
pub fn normalize_openai_schema(v: &Value) -> Value {
    match v {
        Value::Bool(_) => v.clone(),
        Value::Object(map) => {
            let mut out = serde_json::Map::with_capacity(map.len());
            for (k, val) in map {
                match k.as_str() {
                    "type" => match val {
                        Value::String(s) => {
                            out.insert("type".into(), Value::String(s.clone()));
                        }
                        Value::Array(a) => {
                            let t = a
                                .iter()
                                .find(|x| x.as_str().map(|s| s != "null").unwrap_or(true))
                                .cloned()
                                .unwrap_or_else(|| Value::String("object".into()));
                            out.insert("type".into(), t);
                        }
                        other => {
                            out.insert("type".into(), other.clone());
                        }
                    },
                    "properties" => {
                        if let Value::Object(props) = val {
                            let mut p = serde_json::Map::with_capacity(props.len());
                            for (pk, pv) in props {
                                p.insert(pk.clone(), normalize_openai_schema(pv));
                            }
                            out.insert("properties".into(), Value::Object(p));
                        }
                    }
                    "items" | "additionalProperties" => {
                        out.insert(k.clone(), normalize_openai_schema(val));
                    }
                    "anyOf" | "oneOf" | "allOf" => {
                        if let Value::Array(arr) = val {
                            out.insert(
                                k.clone(),
                                Value::Array(arr.iter().map(normalize_openai_schema).collect()),
                            );
                        }
                    }
                    _ => {
                        out.insert(k.clone(), val.clone());
                    }
                }
            }
            if !out.contains_key("type") {
                out.insert("type".into(), Value::String("object".into()));
            }
            Value::Object(out)
        }
        _ => serde_json::json!({ "type": "object" }),
    }
}

/// 活跃 MCP 连接池：server 名 → 客户端。启动时 initialize + tools/list 完成。
pub struct McpPool {
    clients: Mutex<HashMap<String, Arc<AsyncMutex<McpClient>>>>,
}

impl McpPool {
    pub async fn from_config(
        cfgs: &[crate::config::McpServerCfg],
        _io_timeout_ms: u64, // 占位：McpClient 内部固定 IO_TIMEOUT_MS=30_000（mcp.rs 常量）
    ) -> AppResult<Self> {
        let mut map = HashMap::new();
        for c in cfgs {
            let mut client = match c.transport.as_str() {
                "stdio" => {
                    let cmd = c.command.as_deref().unwrap_or_default();
                    if cmd.is_empty() {
                        return Err(AppError::Config(format!(
                            "mcp 服务器 {} 传 stdio 但 command 为空",
                            c.name
                        )));
                    }
                    let (prog, sargs) = normalize_stdio_command(cmd, &c.args);
                    McpClient::connect_stdio(&prog, &sargs).await?
                }
                "http" => {
                    let url = c.url.as_deref().unwrap_or_default();
                    McpClient::connect_http(url)?
                }
                other => {
                    return Err(AppError::Config(format!(
                        "mcp 服务器 {} transport 未知: {other}",
                        c.name
                    )));
                }
            };
            client.initialize().await?;
            map.insert(c.name.clone(), Arc::new(AsyncMutex::new(client)));
        }
        Ok(Self {
            clients: Mutex::new(map),
        })
    }

    pub fn get(&self, server: &str) -> Option<Arc<AsyncMutex<McpClient>>> {
        self.clients.lock().unwrap().get(server).cloned()
    }

    pub fn servers(&self) -> Vec<String> {
        self.clients.lock().unwrap().keys().cloned().collect()
    }

    /// 关停全部（stdio 宽限 3s 后 kill_on_drop 兜底；shutdown(&mut self) 不按值消费）。
    pub async fn shutdown(&self) {
        let clients: Vec<_> = self
            .clients
            .lock()
            .unwrap()
            .drain()
            .map(|(_, c)| c)
            .collect();
        for c in clients {
            let mut client = c.lock().await;
            client.shutdown().await;
        }
    }
}

/// registry 侧桥接（纯函数）：按 server/tool_name 查静态池并串行调用
/// （AsyncMutex 保每 server 串行）。注册见 registry.rs 的 register_mcp_tools。
pub async fn call_mcp_tool(server: &str, tool_name: &str, args: Value) -> AppResult<Value> {
    // 池在 runtime 里通过 set_pool 注入的静态槽拿到；未注入 → 报错提示装配问题。
    let pool = pool_slot()
        .lock()
        .unwrap()
        .clone()
        .ok_or_else(|| AppError::Mcp(format!("MCP 池未装配（{server}）")))?;
    let client = pool
        .get(server)
        .ok_or_else(|| AppError::Mcp(format!("MCP 服务器未连接: {server}")))?;
    let mut c = client.lock().await;
    let text = c.call_tool(tool_name, args).await?;
    Ok(serde_json::json!({ "text": text }))
}

/// 简单全局槽（单进程单 bot；多实例用 OnceLock 替换）。
static POOL: Mutex<Option<Arc<McpPool>>> = Mutex::new(None);

fn pool_slot() -> &'static Mutex<Option<Arc<McpPool>>> {
    &POOL
}

pub fn set_pool(p: Arc<McpPool>) {
    *pool_slot().lock().unwrap() = Some(p);
}
