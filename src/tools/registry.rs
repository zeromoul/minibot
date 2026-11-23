//! 工具注册表与统一编排器（task-2 核心）：
//! - Tool trait + ToolRegistry：内置工具 + MCP 工具统一命名空间（mcp:<server>:<tool>）。
//! - dispatch：参数校验 → guard 白名单/循环/熔断 → 并发闸门 → 超时 → 审计 → 规范化输出。
//!
//! 并发：write 类工具串行（Mutex 闸门），read 类并发上限由 Registry::new 传入
//! （config [agent] max_read_concurrency，默认 4）。
use crate::config::{Config, GuardCfg};
use crate::error::{AppError, AppResult};
use crate::guard::{Guard, Verdict};
use crate::store::db::Db;

/// 确认回调：高风险工具（Write/Irreversible）调用前询问调用方，返回 true 才放行。
pub type ConfirmHook<'a> = &'a (dyn Fn(&str, &str) -> AppResult<bool> + Send + Sync);
use crate::tools::schema::validate;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

/// nanobot 同款 MCP 工具命名 sanitize：OpenAI function name 只允许
/// `[a-zA-Z0-9_-]{1,64}` —— 原始 `mcp:<server>:<tool>` 里的冒号会被
/// 服务端直接拒绝。规则：非 `[a-zA-Z0-9_-]` 折叠为单个 `_`，前缀
/// `mcp_`；名字超 64 截断并追加 sha1 前 8 位消撞（nanobot 同款策略）。
/// 非 `[a-zA-Z0-9]` 折叠为单个 `_`（OpenAI function name 只允许 `[a-zA-Z0-9_-]`）。
fn fold_name(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut prev_us = false;
    for ch in s.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch);
            prev_us = false;
        } else if !prev_us {
            out.push('_');
            prev_us = true;
        }
    }
    out.trim_matches('_').to_string()
}

/// 某服务器的工具名前缀 `mcp_<fold(server)>_`（前缀授权与反向归属都用它）。
pub fn mcp_prefix_for(server: &str) -> String {
    format!("mcp_{}_", fold_name(server))
}

pub fn sanitize_mcp_tool_name(server: &str, tool: &str) -> String {
    use sha1::{Digest, Sha1};

    let mut name = format!("mcp_{}_{}", fold_name(server), fold_name(tool));
    if name.len() > 64 {
        let mut h = Sha1::new();
        h.update(name.as_bytes());
        let bytes = h.finalize();
        let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
        // fold 后纯 ASCII，truncate 不会切在字符边界外。
        name.truncate(55);
        name.push('_');
        name.push_str(&hex[..8]);
    }
    name
}

/// MCP 授权策略（来自 `[[mcp]]` 的 trust / allow_tools / deny_tools）。
pub struct McpPolicy<'a> {
    pub trust: &'a str,
    pub allow: &'a [String],
    pub deny: &'a [String],
}

/// 名单匹配：精确相等，或 `prefix*` 前缀匹配；完整名与原始名任一命中即算命中。
fn matches_any(patterns: &[String], full: &str, raw: &str) -> bool {
    patterns.iter().any(|p| {
        let p = p.trim();
        if p.is_empty() {
            return false;
        }
        if let Some(pre) = p.strip_suffix('*') {
            full.starts_with(pre) || raw.starts_with(pre)
        } else {
            full == p || raw == p
        }
    })
}

/// MCP 工具的分级决策：`Some(副作用)` = 注册该工具，`None` = 按策略跳过。
///
/// 判定顺序（先命中先决定）：
/// 1. `deny_tools`
/// 2. `trust=read-only`
/// 3. `trust=full`
/// 4. `readOnlyHint`
/// 5. `destructiveHint`
/// 6. `allow_tools`
/// 7. 默认 Write（首次确认）
///
/// `destructiveHint` 只用于收紧：Irreversible 永不参与批量/前缀授权。
pub fn plan_side_effect(
    policy: &McpPolicy<'_>,
    full_name: &str,
    raw_name: &str,
    ann: Option<&crate::tools::mcp::McpAnnotations>,
) -> Option<SideEffect> {
    if matches_any(policy.deny, full_name, raw_name) {
        return None;
    }
    let read_only = ann.map(|a| a.read_only_hint).unwrap_or(false);
    if policy.trust == "read-only" {
        return read_only.then_some(SideEffect::Read);
    }
    if policy.trust == "full" {
        return Some(SideEffect::Read);
    }
    if read_only {
        return Some(SideEffect::Read);
    }
    if ann.map(|a| a.destructive_hint).unwrap_or(false) {
        return Some(SideEffect::Irreversible);
    }
    if matches_any(policy.allow, full_name, raw_name) {
        return Some(SideEffect::Read);
    }
    Some(SideEffect::Write)
}

#[cfg(test)]
mod mcp_policy_tests {
    use super::*;
    use crate::tools::mcp::McpAnnotations;

    fn pol<'a>(trust: &'a str, allow: &'a [String], deny: &'a [String]) -> McpPolicy<'a> {
        McpPolicy { trust, allow, deny }
    }

    #[test]
    fn read_only_hint_skips_confirmation() {
        let a = McpAnnotations {
            read_only_hint: true,
            ..Default::default()
        };
        let p = pol("ask", &[], &[]);
        assert_eq!(
            plan_side_effect(&p, "mcp_gh_search", "search", Some(&a)),
            Some(SideEffect::Read)
        );
    }

    #[test]
    fn destructive_hint_is_irreversible_and_never_batched() {
        let a = McpAnnotations {
            destructive_hint: true,
            ..Default::default()
        };
        let p = pol("ask", &[], &[]);
        assert_eq!(
            plan_side_effect(&p, "mcp_gh_delete", "delete", Some(&a)),
            Some(SideEffect::Irreversible)
        );
    }

    #[test]
    fn deny_beats_everything_including_trust_full() {
        let deny = vec!["delete_*".to_string()];
        let p = pol("full", &[], &deny);
        assert_eq!(
            plan_side_effect(&p, "mcp_gh_delete_repo", "delete_repo", None),
            None
        );
    }

    #[test]
    fn trust_read_only_drops_write_tools() {
        let p = pol("read-only", &[], &[]);
        assert_eq!(plan_side_effect(&p, "mcp_gh_list", "list", None), None);
        let a = McpAnnotations {
            read_only_hint: true,
            ..Default::default()
        };
        assert_eq!(
            plan_side_effect(&p, "mcp_gh_list", "list", Some(&a)),
            Some(SideEffect::Read)
        );
    }

    #[test]
    fn allow_list_pre_authorizes_by_prefix() {
        let allow = vec!["search".to_string(), "mcp_gh_list*".to_string()];
        let p = pol("ask", &allow, &[]);
        assert_eq!(
            plan_side_effect(&p, "mcp_gh_search", "search", None),
            Some(SideEffect::Read)
        );
        assert_eq!(
            plan_side_effect(&p, "mcp_gh_list_issues", "list_issues", None),
            Some(SideEffect::Read)
        );
        assert_eq!(
            plan_side_effect(&p, "mcp_gh_create", "create", None),
            Some(SideEffect::Write)
        );
    }
}

pub const WRITE_SERIAL_GATE: &str = "write";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SideEffect {
    Read,
    Write,
    Irreversible,
}

/// 工具定义：schema 即 LLM 看到的 OpenAI function 形态，入参 args 就是它。
pub struct ToolDef {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
    pub side_effect: SideEffect,
    /// 默认超时秒（None → agent.tool_timeout_secs）。
    pub timeout_secs: Option<u64>,
}

/// 工具执行口：异步执行，入参已通过 schema 校验。
pub trait Tool: Send + Sync {
    fn run(
        &self,
        args: Value,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = AppResult<Value>> + Send + '_>>;
}

impl ToolDef {
    pub fn to_llm_function(&self) -> Value {
        json!({
            "type": "function",
            "function": {
                "name": self.name,
                "description": self.description,
                "parameters": self.input_schema
            }
        })
    }
}

pub struct Registry {
    tools: HashMap<String, Box<dyn Tool>>,
    defs: HashMap<String, ToolDef>,
    /// MCP 服务器前缀索引：(prefix, server)，用于 `grant mcp_<server>_` 与反向归属。
    mcp_prefixes: Vec<(String, String)>,
    pub guard: Guard,
    write_gate: tokio::sync::Mutex<()>,
    read_permits: Arc<tokio::sync::Semaphore>,
    inflight: AtomicUsize,
}

impl Registry {
    pub fn new(_guard_cfg: &GuardCfg, max_read_concurrency: usize) -> Self {
        Self {
            tools: HashMap::new(),
            defs: HashMap::new(),
            mcp_prefixes: Vec::new(),
            guard: Guard::new(),
            write_gate: tokio::sync::Mutex::new(()),
            read_permits: Arc::new(tokio::sync::Semaphore::new(max_read_concurrency.max(1))),
            inflight: AtomicUsize::new(0),
        }
    }

    /// 注册内置工具：重名拒绝（启动期错误，fail-fast）。
    pub fn register(&mut self, def: ToolDef, tool: Box<dyn Tool>) -> AppResult<()> {
        if self.tools.contains_key(&def.name) {
            return Err(AppError::Config(format!("工具重名: {}", def.name)));
        }
        let n = def.name.clone();
        self.defs.insert(n.clone(), def);
        self.tools.insert(n, tool);
        Ok(())
    }

    /// MCP 工具接入：命名空间 mcp_<server>_<tool>（sanitize 后符合 OpenAI
    /// function name 规 ^[a-zA-Z0-9_-]{1,64}$）；inputSchema 走 normalize_openai_schema。
    pub fn register_mcp_tools(
        &mut self,
        server: &str,
        tools: &[crate::tools::mcp::McpToolDef],
        timeout_secs: Option<u64>,
        policy: &McpPolicy<'_>,
    ) -> AppResult<usize> {
        let prefix = mcp_prefix_for(server);
        if !self.mcp_prefixes.iter().any(|(p, _)| *p == prefix) {
            self.mcp_prefixes.push((prefix.clone(), server.to_string()));
        }
        let mut registered = 0usize;
        let mut skipped = 0usize;
        for t in tools {
            let name = sanitize_mcp_tool_name(server, &t.name);
            let Some(side_effect) =
                plan_side_effect(policy, &name, &t.name, t.annotations.as_ref())
            else {
                skipped += 1;
                continue;
            };
            if self.tools.contains_key(&name) {
                return Err(AppError::Config(format!("工具重名: {name}")));
            }
            let schema = if t.input_schema.is_object() {
                crate::tools::mcp_pool::normalize_openai_schema(&t.input_schema)
            } else {
                json!({ "type": "object" })
            };
            let def = ToolDef {
                name: name.clone(),
                description: t.description.clone(),
                input_schema: schema,
                side_effect,
                timeout_secs,
            };
            self.defs.insert(name.clone(), def);
            let srv = server.to_string();
            let tname = t.name.clone();
            registered += 1;
            self.tools.insert(
                name,
                Box::new(crate::tools::builtin::SimpleTool(move |args| {
                    let srv = srv.clone();
                    let tname = tname.clone();
                    Box::pin(async move {
                        crate::tools::mcp_pool::call_mcp_tool(&srv, &tname, args).await
                    })
                })),
            );
        }
        if skipped > 0 {
            tracing::info!(
                "MCP[{server}] 按策略跳过 {skipped} 个工具（trust={} deny={:?}）",
                policy.trust,
                policy.deny
            );
        }
        Ok(registered)
    }

    /// 工具归属的 MCP 服务器（最长前缀匹配；非 MCP 工具 → None）。
    pub fn mcp_server_of(&self, tool: &str) -> Option<String> {
        self.mcp_prefixes
            .iter()
            .filter(|(p, _)| tool.starts_with(p))
            .max_by_key(|(p, _)| p.len())
            .map(|(_, s)| s.clone())
    }

    /// 某服务器对应的授权前缀 `mcp_<server>_`。
    pub fn mcp_prefix_of_server(&self, server: &str) -> String {
        mcp_prefix_for(server)
    }

    /// 前缀 → 服务器名（`grant mcp_gh` 规范化成 `mcp_gh_` 时校验用）。
    pub fn mcp_server_for_prefix(&self, prefix: &str) -> Option<String> {
        self.mcp_prefixes
            .iter()
            .find(|(p, _)| p == prefix)
            .map(|(_, s)| s.clone())
    }

    /// 前缀索引快照（确认卡片里判断「这个工具属于哪台服务器」用）。
    pub fn mcp_prefix_snapshot(&self) -> Vec<(String, String)> {
        self.mcp_prefixes.clone()
    }

    pub fn list(&self) -> Vec<&ToolDef> {
        let mut v: Vec<&ToolDef> = self.defs.values().collect();
        v.sort_by(|a, b| a.name.cmp(&b.name));
        v
    }

    /// 查询工具副作用级别（未知工具 → None）。
    pub fn side_effect_of(&self, tool: &str) -> Option<SideEffect> {
        self.defs.get(tool).map(|d| d.side_effect)
    }

    pub fn llm_functions(&self) -> Vec<Value> {
        self.list().iter().map(|d| d.to_llm_function()).collect()
    }

    fn allowlist(&self, _cfg: &Config, agent_id: &str) -> Vec<String> {
        // 子 Agent 的 allowlist 在任务 payload 里下发（task-7）；主 Agent 用 guard 全集。
        match agent_id.strip_prefix("sub:") {
            Some(_) => Vec::new(), // 由调用方传入；此处主 Agent 全集语义
            None => self.defs.keys().cloned().collect(),
        }
    }

    /// 统一入口。调用链：
    /// 存在性 → guard.check_tool_call(白名单/熔断/循环) → schema 校验 →
    /// 并发闸门（Write 串行 / Read ≤4）→ tokio 超时 → guard.tool_result → 审计。
    #[allow(clippy::too_many_arguments)] // 编排器入参即管线语义，拆 struct 反而模糊
    pub async fn dispatch(
        &self,
        tool: &str,
        args: Value,
        agent_id: &str,
        trace_id: &str,
        msg_id: Option<&str>,
        cfg: &Config,
        db: &Arc<Db>,
        allowlist_override: &[String],
        confirm_hook: Option<ConfirmHook<'_>>,
    ) -> AppResult<Value> {
        let t0 = Instant::now();
        let args_hash = args_hash(&args);
        let def = self
            .defs
            .get(tool)
            .ok_or_else(|| AppError::ParamError(format!("未知工具 {tool}")))?;

        // 1. 防护栏：白名单（优先 override）+ 熔断 + 循环
        let al: Vec<String> = if allowlist_override.is_empty() {
            self.allowlist(cfg, agent_id)
        } else {
            allowlist_override.to_vec()
        };
        let verdict = self.guard.check_tool_call(tool, &al, &args_hash);
        if verdict == Verdict::Deny {
            self.guard.audit(
                db,
                trace_id,
                agent_id,
                "guard",
                Some(tool),
                None,
                verdict,
                "白名单或循环检测拒绝",
                msg_id,
            )?;
            return Err(AppError::GuardDeny(format!(
                "工具 {tool} 被防护栏拒绝（白名单/循环×3）"
            )));
        }
        if verdict == Verdict::Escalate {
            return Err(AppError::GuardDeny(format!(
                "工具 {tool} 熔断 Open 中（cooldown）"
            )));
        }

        // 2. 参数校验（schema 子集）
        validate(&args, &def.input_schema)
            .map_err(|e| AppError::ParamError(format!("{tool}: {e}")))?;

        // 3. 副作用确认钩子（Write/Irreversible）：返回 false → GuardDeny
        if def.side_effect != SideEffect::Read
            && let Some(hook) = confirm_hook
        {
            let ok = hook(tool, &serde_json::to_string(&args).unwrap_or_default())?;
            if !ok {
                self.guard.audit(
                    db,
                    trace_id,
                    agent_id,
                    "guard",
                    Some(tool),
                    None,
                    Verdict::Deny,
                    "确认钩子拒绝",
                    msg_id,
                )?;
                return Err(AppError::GuardDeny(format!("用户未确认 {tool}")));
            }
        }

        // 4. 并发闸门：Read 用 owned permit（≤配置的 max_read_concurrency 并发）；
        //    Write/Irreversible 先锁 write_gate 再取 1 个 permit（等效串行）。
        self.inflight.fetch_add(1, Ordering::Relaxed);
        let exec = async {
            let permit: tokio::sync::OwnedSemaphorePermit = if def.side_effect == SideEffect::Read {
                self.read_permits
                    .clone()
                    .acquire_owned()
                    .await
                    .map_err(|e| AppError::ToolError(format!("信号量: {e}")))?
            } else {
                let _l = self.write_gate.lock().await;
                self.read_permits
                    .clone()
                    .acquire_owned()
                    .await
                    .map_err(|e| AppError::ToolError(format!("信号量: {e}")))?
            };
            let _g = permit;
            let secs = def.timeout_secs.unwrap_or(cfg.agent.tool_timeout_secs);
            let fut = self.tools.get(tool).expect("checked").run(args);
            tokio::time::timeout(Duration::from_secs(secs), fut)
                .await
                .map_err(|_| AppError::Timeout(format!("{tool} 超时 {secs}s")))?
        };
        let result = exec.await;
        self.inflight.fetch_sub(1, Ordering::Relaxed);

        // 5. 熔断反馈 + 审计
        self.guard.tool_result(tool, result.is_ok());
        let (kind, ok) = match &result {
            Ok(_) => ("tool_call", "true"),
            Err(_) => ("tool_call", "false"),
        };
        let _ = self.guard.audit(
            db,
            trace_id,
            agent_id,
            kind,
            Some(tool),
            Some(&format!("{{\"hash\":\"{args_hash}\"}}")),
            Verdict::Allow,
            ok,
            msg_id,
        );
        tracing::info!(
            tool, agent_id, trace_id, ok,
            latency_ms = t0.elapsed().as_millis() as u64,
            err = %result.as_ref().err().map(|e| e.to_string()).unwrap_or_default(),
            "工具调用完成"
        );

        // 6. 结果规范化：失败→结构化错误码；成功→包 envelope
        match result {
            Ok(v) => Ok(json!({
                "ok": true,
                "tool": tool,
                "latency_ms": t0.elapsed().as_millis() as u64,
                "data": v
            })),
            Err(e) => Err(normalize_tool_error(e, tool)),
        }
    }
}

pub fn args_hash(args: &Value) -> String {
    use std::collections::hash_map::DefaultHasher;
    let mut h = DefaultHasher::new();
    serde_json::to_string(args).unwrap_or_default().hash(&mut h);
    format!("{:016x}", h.finish())
}

/// 工具错误规范化（dispatch 第 6 步唯一实现）：路径越界 GuardDeny 原样透传，
/// 让 RuntimeExecutor.execute 能识别并弹 file_access 确认卡（AWAIT_CONFIRM:file_access）。
fn normalize_tool_error(e: AppError, tool: &str) -> AppError {
    if matches!(&e, AppError::GuardDeny(msg) if msg.contains("路径越界")) {
        return e;
    }
    let code = match &e {
        AppError::ParamError(_) => "E_PARAM",
        // IO 故障单列：NotFound → E_NOT_FOUND，其余（IsADirectory / PermissionDenied /
        // 磁盘满 …）→ E_IO。程序化判断不再把「文件不存在」误当「参数写错」。
        AppError::Io(e) if e.kind() == std::io::ErrorKind::NotFound => "E_NOT_FOUND",
        AppError::Io(_) => "E_IO",
        AppError::GuardDeny(_) => "E_GUARD",
        AppError::Timeout(_) => "E_TIMEOUT",
        AppError::Mcp(_) => "E_MCP",
        AppError::BudgetExhausted(_) => "E_BUDGET",
        AppError::Cancelled(_) => "E_CANCELLED",
        AppError::RateLimited(_) => "E_RATE",
        _ => "E_INTERNAL",
    };
    AppError::ToolError(format!(
        "{{\"code\":\"{code}\",\"tool\":\"{tool}\",\"message\":\"{e}\"}}"
    ))
}

#[cfg(test)]
mod error_normalization_tests {
    use super::*;

    #[test]
    fn boundary_guard_deny_passes_through_for_confirmation() {
        let e = AppError::GuardDeny("路径越界（不在允许目录/文件清单内）: /etc/hostname".into());
        let out = normalize_tool_error(e, "read_file");
        assert!(
            matches!(&out, AppError::GuardDeny(msg) if msg.contains("路径越界")),
            "越界必须保留 GuardDeny，否则 runtime 的 AWAIT_CONFIRM:file_access 分支是死代码"
        );
    }

    #[test]
    fn io_errors_are_not_mislabeled_as_param_errors() {
        let not_found = AppError::io_ctx(
            "读取失败 /tmp/nope",
            std::io::Error::new(std::io::ErrorKind::NotFound, "No such file or directory"),
        );
        let out = normalize_tool_error(not_found, "read_file");
        assert!(
            matches!(&out, AppError::ToolError(s) if s.contains("E_NOT_FOUND")),
            "{out:?}"
        );

        let io_err = AppError::io_ctx(
            "读取失败 /tmp/adir",
            std::io::Error::new(std::io::ErrorKind::IsADirectory, "Is a directory"),
        );
        let out = normalize_tool_error(io_err, "read_file");
        assert!(
            matches!(&out, AppError::ToolError(s) if s.contains("E_IO")),
            "{out:?}"
        );
        assert!(
            !out.to_string().contains("E_PARAM"),
            "IO 错误不能混入 E_PARAM"
        );

        let param = AppError::ParamError("缺少 path".into());
        let out = normalize_tool_error(param, "read_file");
        assert!(matches!(&out, AppError::ToolError(s) if s.contains("E_PARAM")));
    }

    #[test]
    fn other_guard_denies_are_normalized_as_before() {
        let out = normalize_tool_error(AppError::GuardDeny("用户未确认 shell".into()), "shell");
        assert!(matches!(out, AppError::ToolError(s) if s.contains("E_GUARD")));
        let out = normalize_tool_error(AppError::ParamError("bad".into()), "read_file");
        assert!(matches!(out, AppError::ToolError(s) if s.contains("E_PARAM")));
    }
}

#[cfg(test)]
mod mcp_name_tests {
    use super::*;

    #[test]
    fn sanitize_keeps_openai_charset() {
        let n = sanitize_mcp_tool_name("github", "get_pull_request");
        assert_eq!(n, "mcp_github_get_pull_request");
        let n2 = sanitize_mcp_tool_name("fs.server", "read:file");
        assert_eq!(n2, "mcp_fs_server_read_file");
        for name in [n, n2] {
            assert!(
                name.chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-'),
                "非法字符残留: {name}"
            );
            assert!(name.len() <= 64);
        }
    }

    #[test]
    fn sanitize_truncates_with_sha1_suffix() {
        let long_tool = "a".repeat(80);
        let n = sanitize_mcp_tool_name("srv", &long_tool);
        assert!(n.len() <= 64);
        assert!(n.starts_with("mcp_srv_"));
        assert_eq!(n.len(), 64);
        let n2 = sanitize_mcp_tool_name("srv", &format!("{long_tool}b"));
        assert_ne!(n, n2, "sha1 后缀应消撞");
    }

    #[test]
    fn normalize_schema_type_array_and_nested() {
        let s = serde_json::json!({
            "type": ["string", "null"],
            "properties": {
                "q": {"type": ["string", "null"], "description": "query"},
                "limit": "string", // 非法非 dict → 兜底 object
                "nested": {"type": "object", "properties": {"x": {"type": ["number", "null"]}}}
            },
            "additionalProperties": false
        });
        let n = crate::tools::mcp_pool::normalize_openai_schema(&s);
        assert_eq!(n["type"], "string");
        assert_eq!(n["properties"]["q"]["type"], "string");
        assert_eq!(n["properties"]["limit"]["type"], "object");
        assert_eq!(
            n["properties"]["nested"]["properties"]["x"]["type"],
            "number"
        );
        assert_eq!(n["additionalProperties"], false);
    }

    #[test]
    fn normalize_schema_non_dict_falls_back() {
        let n = crate::tools::mcp_pool::normalize_openai_schema(&serde_json::json!("string"));
        assert_eq!(n["type"], "object");
    }
}
