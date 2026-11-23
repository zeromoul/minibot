//! MCP 2025-06-18 客户端（task-2）：JSON-RPC 2.0，双传输。
//! - stdio：子进程 stdin/stdout 行分隔 JSON（kill_on_drop，超时即杀）。
//! - Streamable HTTP：POST 端点；Mcp-Session-Id 会话头；后续请求带
//!   MCP-Protocol-Version；响应可为 JSON 或 SSE（取首个 data: JSON）。
//!
//! 规范来源：modelcontextprotocol.io/specification/2025-06-18（transports/tools）。
use crate::error::{AppError, AppResult};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout};

pub const PROTOCOL_VERSION: &str = "2025-06-18";
pub const IO_TIMEOUT_MS: u64 = 30_000;
pub const STDIO_KILL_GRACE_MS: u64 = 3000;
pub const MAX_TOOLS_PAGES: usize = 16;

/// MCP 规范的 tool annotations。第三方可能谎报，只用于「自动分级放宽」，
/// 不当作信任凭据；destructiveHint 只用于收紧（永不批量放行）。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct McpAnnotations {
    #[serde(default, rename = "readOnlyHint")]
    pub read_only_hint: bool,
    #[serde(default, rename = "destructiveHint")]
    pub destructive_hint: bool,
    #[serde(default, rename = "openWorldHint")]
    pub open_world_hint: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpToolDef {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(rename = "inputSchema", default)]
    pub input_schema: Value,
    #[serde(default)]
    pub annotations: Option<McpAnnotations>,
}

#[derive(Serialize)]
struct IdReq<'a> {
    jsonrpc: &'static str,
    id: u64,
    method: &'a str,
    params: Value,
}

#[derive(Serialize)]
struct Notify<'a> {
    jsonrpc: &'static str,
    method: &'a str,
    params: Value,
}

#[derive(Deserialize)]
struct RpcResp {
    #[serde(default)]
    result: Option<Value>,
    #[serde(default)]
    error: Option<RpcErr>,
}

#[derive(Deserialize)]
struct RpcErr {
    code: i64,
    message: String,
}

// 传输句柄为进程级单例（每 MCP server 一个），枚举尺寸差异无实际影响
#[allow(clippy::large_enum_variant)]
enum Transport {
    Stdio {
        #[allow(dead_code)]
        child: Child,
        stdin: ChildStdin,
        out: BufReader<ChildStdout>,
    },
    Http {
        client: reqwest::Client,
        url: String,
        session: Option<String>,
        negotiated: bool,
    },
}

pub struct McpClient {
    t: Transport,
    next_id: u64,
    timeout: Duration,
    server_version: String,
}

impl McpClient {
    /// stdio 传输：spawn 子进程（Windows 隐藏窗口；drop/超时即杀）。
    pub async fn connect_stdio(command: &str, args: &[String]) -> AppResult<Self> {
        let mut cmd = tokio::process::Command::new(command);
        cmd.args(args)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true);
        #[cfg(windows)]
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        let mut child = cmd
            .spawn()
            .map_err(|e| AppError::Mcp(format!("MCP 进程启动失败 {command}: {e}")))?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| AppError::Mcp("MCP 子进程 stdin 缺失".into()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| AppError::Mcp("MCP 子进程 stdout 缺失".into()))?;
        Ok(Self {
            t: Transport::Stdio {
                child,
                stdin,
                out: BufReader::new(stdout),
            },
            next_id: 0,
            timeout: Duration::from_millis(IO_TIMEOUT_MS),
            server_version: String::new(),
        })
    }

    /// Streamable HTTP 传输。
    pub fn connect_http(url: &str) -> AppResult<Self> {
        if url.is_empty() {
            return Err(AppError::ParamError("mcp.http.url 为空".into()));
        }
        Ok(Self {
            t: Transport::Http {
                client: reqwest::Client::new(),
                url: url.to_string(),
                session: None,
                negotiated: false,
            },
            next_id: 0,
            timeout: Duration::from_millis(IO_TIMEOUT_MS),
            server_version: String::new(),
        })
    }

    /// initialize 握手 + notifications/initialized。返回协商后的协议版本。
    pub async fn initialize(&mut self) -> AppResult<String> {
        let res = self
            .request(
                "initialize",
                json!({
                    "protocolVersion": PROTOCOL_VERSION,
                    "capabilities": {},
                    "clientInfo": {"name": "minibot", "version": env!("CARGO_PKG_VERSION")}
                }),
            )
            .await?;
        let ver = res
            .get("protocolVersion")
            .and_then(Value::as_str)
            .unwrap_or(PROTOCOL_VERSION)
            .to_string();
        self.server_version = res
            .get("serverInfo")
            .and_then(|s| s.get("version"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if let Transport::Http { negotiated, .. } = &mut self.t {
            *negotiated = true;
        }
        self.notify("notifications/initialized", json!({})).await?;
        Ok(ver)
    }

    /// tools/list 全量分页拉取（cursor 循环，上限 MAX_TOOLS_PAGES 页）。
    pub async fn list_tools(&mut self) -> AppResult<Vec<McpToolDef>> {
        let mut out = Vec::new();
        let mut cursor: Option<String> = None;
        for _ in 0..MAX_TOOLS_PAGES {
            let params = match &cursor {
                Some(c) => json!({"cursor": c}),
                None => json!({}),
            };
            let res = self.request("tools/list", params).await?;
            let tools = res
                .get("tools")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            for t in tools {
                let d: McpToolDef = serde_json::from_value(t)
                    .map_err(|e| AppError::Mcp(format!("MCP tool def 解析失败: {e}")))?;
                out.push(d);
            }
            cursor = res
                .get("nextCursor")
                .and_then(Value::as_str)
                .map(String::from);
            if cursor.is_none() {
                break;
            }
        }
        Ok(out)
    }

    /// tools/call：拼接 text content；isError=true → ToolError（结构化失败）。
    pub async fn call_tool(&mut self, name: &str, arguments: Value) -> AppResult<String> {
        let res = self
            .request("tools/call", json!({"name": name, "arguments": arguments}))
            .await?;
        let is_err = res.get("isError").and_then(Value::as_bool).unwrap_or(false);
        let mut text = String::new();
        if let Some(items) = res.get("content").and_then(Value::as_array) {
            for c in items {
                match c.get("type").and_then(Value::as_str) {
                    Some("text") => {
                        if let Some(t) = c.get("text").and_then(Value::as_str) {
                            if !text.is_empty() {
                                text.push('\n');
                            }
                            text.push_str(t);
                        }
                    }
                    Some(other) => {
                        // 非 text 内容（image/audio/resource）：占位标注，媒体落盘另案。
                        if !text.is_empty() {
                            text.push('\n');
                        }
                        text.push_str(&format!("[non-text content: {other}]"));
                    }
                    None => {}
                }
            }
        }
        if is_err {
            return Err(AppError::ToolError(if text.is_empty() {
                "MCP 工具返回 isError=true".into()
            } else {
                text
            }));
        }
        if text.is_empty() {
            text = "{}".into();
        }
        Ok(text)
    }

    /// 优雅关停：stdio 关 stdin → 等待宽限；HTTP 无连接可关。
    pub async fn shutdown(&mut self) {
        if let Transport::Stdio { child, stdin, .. } = &mut self.t {
            let _ = stdin.shutdown().await;
            let _ = tokio::time::timeout(Duration::from_millis(STDIO_KILL_GRACE_MS), child.wait())
                .await;
        }
    }

    pub fn server_version(&self) -> &str {
        &self.server_version
    }

    async fn request(&mut self, method: &str, params: Value) -> AppResult<Value> {
        self.next_id += 1;
        let id = self.next_id;
        let req_v = IdReq {
            jsonrpc: "2.0",
            id,
            method,
            params,
        };
        match &mut self.t {
            Transport::Stdio { stdin, out, .. } => {
                let line = serde_json::to_string(&req_v).map_err(AppError::Json)?;
                let write = async {
                    stdin.write_all(line.as_bytes()).await?;
                    stdin.write_all(b"\n").await?;
                    stdin.flush().await
                };
                tokio::time::timeout(self.timeout, write)
                    .await
                    .map_err(|_| AppError::Timeout("MCP stdio 写超时".into()))?
                    .map_err(|e| AppError::Mcp(format!("MCP stdio 写失败: {e}")))?;
                read_id_resp(out, id, self.timeout).await
            }
            Transport::Http {
                client,
                url,
                session,
                negotiated,
            } => {
                let body = serde_json::to_value(&req_v).map_err(AppError::Json)?;
                let t = self.timeout;
                let neg = *negotiated;
                http_post(client, url, session, neg, t, &body, true)
                    .await?
                    .ok_or_else(|| AppError::Mcp("MCP HTTP 缺少响应体".into()))
            }
        }
    }

    async fn notify(&mut self, method: &str, params: Value) -> AppResult<()> {
        match &mut self.t {
            Transport::Stdio { stdin, .. } => {
                let line = serde_json::to_string(&Notify {
                    jsonrpc: "2.0",
                    method,
                    params,
                })
                .map_err(AppError::Json)?;
                let write = async {
                    stdin.write_all(line.as_bytes()).await?;
                    stdin.write_all(b"\n").await?;
                    stdin.flush().await
                };
                tokio::time::timeout(self.timeout, write)
                    .await
                    .map_err(|_| AppError::Timeout("MCP stdio 通知写超时".into()))?
                    .map_err(|e| AppError::Mcp(format!("MCP stdio 通知写失败: {e}")))?;
                Ok(())
            }
            Transport::Http {
                client,
                url,
                session,
                negotiated,
            } => {
                let body = serde_json::to_value(&Notify {
                    jsonrpc: "2.0",
                    method,
                    params,
                })
                .map_err(AppError::Json)?;
                let t = self.timeout;
                let neg = *negotiated;
                http_post(client, url, session, neg, t, &body, false).await?;
                Ok(())
            }
        }
    }
}

/// stdio 读循环：跳过通知/无法解析行，直到 id 匹配的响应。
async fn read_id_resp(
    out: &mut BufReader<ChildStdout>,
    id: u64,
    timeout: Duration,
) -> AppResult<Value> {
    let fut = async {
        loop {
            let mut line = String::new();
            let n = out
                .read_line(&mut line)
                .await
                .map_err(|e| AppError::Mcp(format!("MCP stdio 读失败: {e}")))?;
            if n == 0 {
                return Err(AppError::Mcp("MCP 子进程 stdout 已关闭".into()));
            }
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let v: Value = match serde_json::from_str(line) {
                Ok(v) => v,
                Err(_) => continue, // 非 JSON 行（服务器日志混入）忽略
            };
            if v.get("id").and_then(Value::as_u64) == Some(id) {
                let resp: RpcResp = serde_json::from_value(v)
                    .map_err(|e| AppError::Mcp(format!("MCP RPC 响应解析失败: {e}")))?;
                if let Some(e) = resp.error {
                    return Err(AppError::Mcp(format!(
                        "MCP RPC error {}: {}",
                        e.code, e.message
                    )));
                }
                return Ok(resp.result.unwrap_or(Value::Null));
            }
        }
    };
    tokio::time::timeout(timeout, fut)
        .await
        .map_err(|_| AppError::Timeout(format!("MCP stdio 响应超时 {timeout:?}")))?
}

/// HTTP POST 单次往返。expect_reply=false（通知）只取 session 头，不解析体。
async fn http_post(
    client: &reqwest::Client,
    url: &str,
    session: &mut Option<String>,
    negotiated: bool,
    timeout: Duration,
    body: &Value,
    expect_reply: bool,
) -> AppResult<Option<Value>> {
    let mut req = client
        .post(url)
        .header("Accept", "application/json, text/event-stream");
    if let Some(s) = session.as_deref() {
        req = req.header("Mcp-Session-Id", s);
    }
    if negotiated {
        req = req.header("MCP-Protocol-Version", PROTOCOL_VERSION);
    }
    let resp = tokio::time::timeout(timeout, req.json(body).send())
        .await
        .map_err(|_| AppError::Timeout("MCP HTTP 请求超时".into()))?
        .map_err(|e| AppError::Mcp(format!("MCP HTTP 请求失败: {e}")))?;
    if let Some(s) = resp
        .headers()
        .get("mcp-session-id")
        .and_then(|v| v.to_str().ok())
    {
        *session = Some(s.to_string());
    }
    let status = resp.status();
    let text = tokio::time::timeout(timeout, resp.text())
        .await
        .map_err(|_| AppError::Timeout("MCP HTTP 读体超时".into()))?
        .map_err(|e| AppError::Mcp(format!("MCP HTTP 读体失败: {e}")))?;
    if !expect_reply || status.as_u16() == 202 || text.trim().is_empty() {
        return Ok(None);
    }
    let payload = extract_json_payload(&text)
        .ok_or_else(|| AppError::Mcp("MCP HTTP 响应既非 JSON 也非 SSE".into()))?;
    let resp_v: RpcResp = serde_json::from_value(payload)
        .map_err(|e| AppError::Mcp(format!("MCP RPC 解析失败: {e}")))?;
    if let Some(e) = resp_v.error {
        return Err(AppError::Mcp(format!(
            "MCP RPC error {}: {}",
            e.code, e.message
        )));
    }
    Ok(Some(resp_v.result.unwrap_or(Value::Null)))
}

/// 裸 JSON 或 SSE（event: x\ndata: {...}）→ 首个可解析 JSON。
fn extract_json_payload(text: &str) -> Option<Value> {
    if let Ok(v) = serde_json::from_str::<Value>(text.trim()) {
        return Some(v);
    }
    for line in text.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("data:") {
            let rest = rest.trim();
            if rest.is_empty() {
                continue;
            }
            if let Ok(v) = serde_json::from_str::<Value>(rest) {
                return Some(v);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rpc_req_shape() {
        let req = IdReq {
            jsonrpc: "2.0",
            id: 7,
            method: "tools/list",
            params: json!({}),
        };
        let s = serde_json::to_string(&req).unwrap();
        assert!(s.contains(r#""jsonrpc":"2.0""#));
        assert!(s.contains(r#""method":"tools/list""#));
        assert!(s.contains(r#""id":7"#));
    }

    #[test]
    fn resp_and_sse_parse() {
        let raw = r#"{"jsonrpc":"2.0","id":3,"result":{"tools":[{"name":"t1","description":"d","inputSchema":{"type":"object"}}]}}"#;
        let v: Value = serde_json::from_str(raw).unwrap();
        let resp: RpcResp = serde_json::from_value(v).unwrap();
        let tools = resp.result.unwrap().get("tools").unwrap().clone();
        assert_eq!(tools.as_array().unwrap().len(), 1);
        let d: McpToolDef = serde_json::from_value(tools.as_array().unwrap()[0].clone()).unwrap();
        assert_eq!(d.name, "t1");
        assert_eq!(
            d.input_schema.get("type").and_then(Value::as_str),
            Some("object")
        );

        let sse =
            "event: message\ndata: {\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"ok\":true}}\n\n";
        let p = extract_json_payload(sse).unwrap();
        assert_eq!(p["result"]["ok"], serde_json::Value::Bool(true));
        assert!(extract_json_payload("not json at all").is_none());
    }
}
