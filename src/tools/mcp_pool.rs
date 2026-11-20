//! MCP 工具桥接（task-2）：registry 的 Tool 实现持有 server 名，运行期查
//! McpPool 里活跃的 McpClient 调 tools/call。池由 runtime 启动时建立并保持长连接。
use crate::error::{AppError, AppResult};
use serde_json::Value;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tokio::sync::Mutex as AsyncMutex;

use crate::tools::mcp::McpClient;
use crate::tools::registry::Tool;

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
                    McpClient::connect_stdio(cmd, &c.args).await?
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

/// registry 侧桥接体：持有 server 名 + 原始工具名；run 时查池并串行调用
/// （AsyncMutex 保每 server 串行）。注册表负责把两者在 register_mcp_tools 时写入。
pub struct McpBackedTool {
    server: String,
    tool_name: String,
}

impl McpBackedTool {
    pub fn new(server: &str, tool_name: &str) -> Self {
        Self {
            server: server.to_string(),
            tool_name: tool_name.to_string(),
        }
    }
}

impl Tool for McpBackedTool {
    fn run(
        &self,
        args: Value,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = AppResult<Value>> + Send + '_>> {
        Box::pin(async move {
            // 池在 runtime 里通过 set_pool 注入的静态槽拿到；未注入 → 报错提示装配问题。
            let pool = pool_slot()
                .lock()
                .unwrap()
                .clone()
                .ok_or_else(|| AppError::Mcp(format!("MCP 池未装配（{}）", self.server)))?;
            let client = pool
                .get(&self.server)
                .ok_or_else(|| AppError::Mcp(format!("MCP 服务器未连接: {}", self.server)))?;
            let mut c = client.lock().await;
            let text = c.call_tool(&self.tool_name, args).await?;
            Ok(serde_json::json!({ "text": text }))
        })
    }
}

/// 简单全局槽（单进程单 bot；多实例用 OnceLock 替换）。
static POOL: Mutex<Option<Arc<McpPool>>> = Mutex::new(None);

fn pool_slot() -> &'static Mutex<Option<Arc<McpPool>>> {
    &POOL
}

pub fn set_pool(p: Arc<McpPool>) {
    *pool_slot().lock().unwrap() = Some(p);
}
