//! 规划与推理：Plan-and-Execute + ReAct 内循环 + Reflexion-lite（task-4 设计，dist/DESIGN-NOTES.md）。
//! 自包含：通过 `ToolExecutor` / `LlmBridge` 两个 trait 与工具层、LLM 层解耦，
//! runtime 组装时用工具注册表和 llm::Client 实现这两个 trait 注入。

use std::collections::{HashMap, HashSet, VecDeque};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use futures_util::future::join_all;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::error::AppError;

pub const MAX_PLAN_NODES: usize = 12;
pub const MAX_STEPS_PER_NODE: usize = 8;
pub const OBS_TRUNCATE: usize = 2000;
pub const TOKEN_BUDGET: u64 = 50_000;
pub const WALL_CLOCK: Duration = Duration::from_secs(120);
pub const CYCLE_LIMIT: usize = 3;
pub const NO_PROGRESS_LIMIT: usize = 5;
pub const REPLAN_ATTEMPTS: u32 = 2;
/// 同层（依赖全就绪）节点的最大并发数。
pub const MAX_PARALLEL_NODES: usize = 4;

/// 工具执行上下文（随会话下发）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCtx {
    pub session_id: String,
    pub msg_id: String,
    pub user_openid: String,
    pub conversation_id: String,
}

/// planner 视角的工具执行口：runtime 侧用「guard.check_tool_call → registry.dispatch」实现。
pub trait ToolExecutor: Send + Sync {
    fn execute(
        &self,
        tool: &str,
        args_json: &str,
        ctx: &ToolCtx,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<String, AppError>> + Send + '_>>;
    fn list_tools(&self) -> Vec<String>;
}

/// planner 视角的 LLM 口：complete(kind, prompt) -> (text, tokens_used)。
pub trait LlmBridge: Send + Sync {
    #[allow(clippy::type_complexity)] // trait 方法签名即 BoxFuture 形态
    fn complete(
        &self,
        kind: &str,
        prompt: &str,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<(String, u64), AppError>> + Send + '_>,
    >;
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub enum NodeStatus {
    #[default]
    Pending,
    Running,
    Done,
    Failed,
    Skipped,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlanNode {
    pub id: String,
    pub goal: String,
    #[serde(default)]
    pub tool_hint: String,
    #[serde(default)]
    pub deps: Vec<String>,
    #[serde(default)]
    pub validator: String,
    #[serde(default)]
    pub status: NodeStatus,
    #[serde(default)]
    pub attempts: u32,
    #[serde(default)]
    pub result: String,
}

impl PlanNode {
    /// 校验器：nonempty / json / startswith:<prefix> / 空=自动通过。
    pub fn validate(&self, obs: &str) -> Result<(), AppError> {
        let v = self.validator.trim();
        if v.is_empty() || v == "nonempty" {
            if obs.trim().is_empty() && v == "nonempty" {
                return Err(AppError::ParamError("validator nonempty failed".into()));
            }
            return Ok(());
        }
        if let Some(p) = v.strip_prefix("startswith:") {
            if !obs.trim_start().starts_with(p) {
                return Err(AppError::ParamError(format!(
                    "validator startswith:{p} failed"
                )));
            }
            return Ok(());
        }
        if v == "json" {
            serde_json::from_str::<serde_json::Value>(obs.trim())
                .map_err(|e| AppError::ParamError(format!("validator json failed: {e}")))?;
            return Ok(());
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum TerminationReason {
    RootDone,
    TokenBudgetExhausted,
    WallClockExceeded,
    LoopDetected,
    NoProgress,
    ParseFallbackReAct,
}

/// LLM 生成的计划 JSON。
#[derive(Debug, Clone, Deserialize)]
pub struct PlanSpec {
    pub nodes: Vec<PlanNode>,
}

impl PlanSpec {
    pub fn parse(text: &str) -> Result<Self, AppError> {
        // 容忍 markdown 代码围栏
        let s = text.trim();
        let s = s
            .strip_prefix("```json")
            .or_else(|| s.strip_prefix("```"))
            .unwrap_or(s);
        let s = s.strip_suffix("```").unwrap_or(s).trim();
        let spec: PlanSpec = serde_json::from_str(s)
            .map_err(|e| AppError::ParamError(format!("plan json parse: {e}")))?;
        if spec.nodes.is_empty() {
            return Err(AppError::ParamError("plan has no nodes".into()));
        }
        if spec.nodes.len() > MAX_PLAN_NODES {
            return Err(AppError::ParamError(format!(
                "plan exceeds {MAX_PLAN_NODES} nodes"
            )));
        }
        let ids: HashSet<&str> = spec.nodes.iter().map(|n| n.id.as_str()).collect();
        for n in &spec.nodes {
            for d in &n.deps {
                if !ids.contains(d.as_str()) {
                    return Err(AppError::ParamError(format!(
                        "node {} depends on missing {}",
                        n.id, d
                    )));
                }
            }
        }
        Ok(spec)
    }
}

/// Kahn 拓扑排序；带环 → ParamError。
pub fn toposort(nodes: &[PlanNode]) -> Result<Vec<usize>, AppError> {
    let mut indeg = vec![0usize; nodes.len()];
    let mut deps_of: Vec<Vec<usize>> = vec![Vec::new(); nodes.len()];
    let idx: HashMap<&str, usize> = nodes
        .iter()
        .enumerate()
        .map(|(i, n)| (n.id.as_str(), i))
        .collect();
    for (i, n) in nodes.iter().enumerate() {
        for d in &n.deps {
            let j = idx.get(d.as_str()).copied().ok_or_else(|| {
                AppError::ParamError(format!("missing dep {d} for node {}", n.id))
            })?;
            indeg[i] += 1;
            deps_of[j].push(i);
        }
    }
    let mut q: VecDeque<usize> = (0..nodes.len()).filter(|&i| indeg[i] == 0).collect();
    let mut order = Vec::with_capacity(nodes.len());
    while let Some(i) = q.pop_front() {
        order.push(i);
        for &j in &deps_of[i] {
            indeg[j] -= 1;
            if indeg[j] == 0 {
                q.push_back(j);
            }
        }
    }
    if order.len() != nodes.len() {
        return Err(AppError::ParamError("plan contains a cycle".into()));
    }
    Ok(order)
}

#[derive(Debug)]
struct LoopDetector {
    last: Option<(String, u64)>,
    count: usize,
    last_obs: Option<u64>,
    no_progress: usize,
}

impl LoopDetector {
    fn new() -> Self {
        Self {
            last: None,
            count: 0,
            last_obs: None,
            no_progress: 0,
        }
    }
    fn observe(&mut self, tool: &str, args_hash: u64, obs_hash: u64) -> Option<TerminationReason> {
        let key = (tool.to_string(), args_hash);
        if self.last.as_ref() == Some(&key) {
            self.count += 1;
            if self.count >= CYCLE_LIMIT {
                return Some(TerminationReason::LoopDetected);
            }
        } else {
            self.last = Some(key);
            self.count = 1;
        }
        if self.last_obs == Some(obs_hash) {
            self.no_progress += 1;
            if self.no_progress >= NO_PROGRESS_LIMIT {
                return Some(TerminationReason::NoProgress);
            }
        } else {
            self.last_obs = Some(obs_hash);
            self.no_progress = 0;
        }
        None
    }
}

/// ReAct 单节点内循环结果。
struct NodeOutcome {
    obs: String,
    ok: bool,
    reason: Option<TerminationReason>,
}

/// ReAct 步解析：{"thought","action":"tool"|“finish”,"args":{...},"answer":...}
#[derive(Debug, Deserialize)]
struct ReactStep {
    /// 模型思维链（预留排错展示，当前不消费）
    #[allow(dead_code)]
    thought: String,
    action: String,
    #[serde(default)]
    args: serde_json::Value,
    #[serde(default)]
    answer: Option<String>,
}

/// 整个 planner：plan → 逐节点 ReAct → 反思。
pub struct Planner<E: ToolExecutor, L: LlmBridge> {
    executor: std::sync::Arc<E>,
    llm: std::sync::Arc<L>,
    ctx: ToolCtx,
    experiences: Vec<String>,
    /// 累计 token 预算计数（原子：同层节点并发执行时共享累加）。
    tokens_used: AtomicU64,
    /// 同层节点最大并发数（可配置，默认 MAX_PARALLEL_NODES=4；1=串行）。
    max_parallel: usize,
}

impl<E: ToolExecutor, L: LlmBridge> Planner<E, L> {
    pub fn new(
        executor: std::sync::Arc<E>,
        llm: std::sync::Arc<L>,
        ctx: ToolCtx,
        experiences: Vec<String>,
    ) -> Self {
        Self {
            executor,
            llm,
            ctx,
            experiences,
            tokens_used: AtomicU64::new(0),
            max_parallel: MAX_PARALLEL_NODES,
        }
    }

    /// 设置同层节点最大并发数（config [agent] max_parallel_nodes；0 视为 1）。
    pub fn set_max_parallel(&mut self, n: usize) {
        self.max_parallel = n.max(1);
    }

    fn fnv1a(&self, s: &str) -> u64 {
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        for b in s.as_bytes() {
            h ^= *b as u64;
            h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
        h
    }

    async fn llm_call(&self, kind: &str, prompt: &str) -> Result<String, AppError> {
        let (text, tok) = self.llm.complete(kind, prompt).await?;
        self.tokens_used.fetch_add(tok, Ordering::Relaxed);
        Ok(text)
    }

    /// 生成计划（解析失败重试 1 次，再失败 → 纯 ReAct 单节点降级）。
    pub async fn make_plan(&mut self, goal: &str) -> (Vec<PlanNode>, TerminationReason) {
        let tools = self.executor.list_tools().join(", ");
        let exp = if self.experiences.is_empty() {
            String::new()
        } else {
            format!("\n相关经验：\n- {}", self.experiences.join("\n- "))
        };
        let prompt = format!(
            "你是任务规划器。目标：{goal}\n可用工具：{tools}{exp}\n\
             输出 JSON：{{\"nodes\":[{{\"id\":\"n0\",\"goal\":\"...\",\"tool_hint\":\"...\",\"deps\":[],\"validator\":\"nonempty|json|startswith:<p>\"}}]}}\n\
             最多 {MAX_PLAN_NODES} 个节点，最后一个节点 id 必须为 root 且 goal 是「汇总答复用户」。只输出 JSON。"
        );
        for _ in 0..2 {
            match self.llm_call("plan", &prompt).await {
                Ok(text) => match PlanSpec::parse(&text) {
                    Ok(spec) => return (spec.nodes, TerminationReason::RootDone),
                    Err(_) => continue,
                },
                Err(_) => continue,
            }
        }
        // 降级：单节点纯 ReAct
        (
            vec![PlanNode {
                id: "root".into(),
                goal: goal.to_string(),
                tool_hint: String::new(),
                deps: vec![],
                validator: String::new(),
                status: NodeStatus::Pending,
                attempts: 0,
                result: String::new(),
            }],
            TerminationReason::ParseFallbackReAct,
        )
    }

    async fn run_node_react(
        &self,
        node: &PlanNode,
        prev_results: &HashMap<String, String>,
        started: Instant,
    ) -> NodeOutcome {
        let mut detector = LoopDetector::new();
        let mut steps = 0usize;
        let mut transcript = String::new();
        let tools = self.executor.list_tools().join(", ");
        let deps_ctx: String = node
            .deps
            .iter()
            .filter_map(|d| prev_results.get(d).map(|r| format!("- {d}: {r}")))
            .collect::<Vec<_>>()
            .join("\n");
        loop {
            // 终止：预算 / 墙钟 / 步数
            if self.tokens_used.load(Ordering::Relaxed) >= TOKEN_BUDGET {
                return NodeOutcome {
                    obs: String::new(),
                    ok: false,
                    reason: Some(TerminationReason::TokenBudgetExhausted),
                };
            }
            if started.elapsed() >= WALL_CLOCK {
                return NodeOutcome {
                    obs: String::new(),
                    ok: false,
                    reason: Some(TerminationReason::WallClockExceeded),
                };
            }
            if steps >= MAX_STEPS_PER_NODE {
                return NodeOutcome {
                    obs: transcript,
                    ok: false,
                    reason: None,
                };
            }
            steps += 1;
            let prompt = format!(
                "你是 ReAct 执行器。节点目标：{}\n依赖结果：\n{}\n可用工具：{}\n历史：\n{}\n\
                 输出 JSON：{{\"thought\":\"...\",\"action\":\"<tool名|finish>\",\"args\":{{}},\"answer\":\"finish 时的最终答复\"}}。只输出 JSON。",
                node.goal, deps_ctx, tools, transcript
            );
            let text = match self.llm_call("tool", &prompt).await {
                Ok(t) => t,
                Err(e) => {
                    return NodeOutcome {
                        obs: transcript,
                        ok: false,
                        reason: None,
                    }
                    .with_err(e);
                }
            };
            let step: ReactStep = match serde_json::from_str(strip_fence(&text).trim()) {
                Ok(s) => s,
                Err(_) => {
                    return NodeOutcome {
                        obs: transcript,
                        ok: false,
                        reason: None,
                    };
                }
            };
            if step.action == "finish" {
                let ans = step.answer.unwrap_or_default();
                if let Err(e) = node.validate(&ans) {
                    transcript.push_str(&format!("\n[validator] {e}"));
                    continue;
                }
                return NodeOutcome {
                    obs: ans,
                    ok: true,
                    reason: None,
                };
            }
            let args_json = serde_json::to_string(&step.args).unwrap_or_else(|_| "{}".into());
            let obs = match self
                .executor
                .execute(&step.action, &args_json, &self.ctx)
                .await
            {
                Ok(o) => o,
                Err(e) => format!("TOOL_ERROR: {e}"),
            };
            let obs = truncate(&obs, OBS_TRUNCATE);
            transcript.push_str(&format!("\n> {} {}\n{}", step.action, args_json, obs));
            if let Some(r) =
                detector.observe(&step.action, self.fnv1a(&args_json), self.fnv1a(&obs))
            {
                return NodeOutcome {
                    obs: transcript,
                    ok: false,
                    reason: Some(r),
                };
            }
        }
    }

    /// 主入口：plan → execute → 终止原因。
    pub async fn run(&mut self, goal: &str) -> Result<(String, TerminationReason), AppError> {
        let started = Instant::now();
        let (mut nodes, mut reason) = self.make_plan(goal).await;
        let mut results: HashMap<String, String> = HashMap::new();
        'outer: for _attempt_round in 0..2u32 {
            let order = toposort(&nodes)?;
            let mut dirty: HashSet<usize> = HashSet::new();
            'levels: loop {
                // 同层并发：依赖全部就绪（Done 且未标脏）的待跑节点，一批最多 MAX_PARALLEL_NODES 个
                let ready: Vec<usize> = order
                    .iter()
                    .copied()
                    .filter(|&i| {
                        let n = &nodes[i];
                        let need_run = n.status == NodeStatus::Pending || dirty.contains(&i);
                        need_run
                            && n.deps.iter().all(|d| {
                                nodes.iter().enumerate().any(|(j, x)| {
                                    x.id == *d
                                        && x.status == NodeStatus::Done
                                        && !dirty.contains(&j)
                                })
                            })
                    })
                    .take(self.max_parallel)
                    .collect();
                if ready.is_empty() {
                    break 'levels;
                }
                let futs = ready.iter().map(|&i| {
                    let node = nodes[i].clone();
                    let planner = &*self;
                    let results = &results;
                    async move { (i, planner.run_node_react(&node, results, started).await) }
                });
                let outs = join_all(futs).await;
                let mut retry_round = false;
                for (i, out) in outs {
                    let node_id = nodes[i].id.clone();
                    nodes[i].status = if out.ok {
                        NodeStatus::Done
                    } else {
                        NodeStatus::Failed
                    };
                    nodes[i].attempts += 1;
                    nodes[i].result = out.obs.clone();
                    if let Some(r) = out.reason {
                        reason = r;
                        break 'outer;
                    }
                    if out.ok {
                        results.insert(node_id, out.obs);
                    } else {
                        // 失败：attempts≥2 → 局部重规划（脏区=失败节点+下游），本轮内重跑；否则外层重试
                        if nodes[i].attempts >= REPLAN_ATTEMPTS {
                            let downstream: Vec<usize> = nodes
                                .iter()
                                .enumerate()
                                .filter(|(_, n)| n.deps.contains(&node_id))
                                .map(|(j, _)| j)
                                .collect();
                            nodes[i].status = NodeStatus::Pending;
                            dirty.insert(i);
                            for &d in &downstream {
                                nodes[d].status = NodeStatus::Pending;
                                dirty.insert(d);
                            }
                        } else {
                            retry_round = true; // 外层重试整轮
                        }
                    }
                }
                if retry_round {
                    continue 'outer;
                }
            }
            // 全部完成 → root 结果即答案
            let root = nodes
                .iter()
                .rev()
                .find(|n| n.id == "root")
                .cloned()
                .unwrap_or_else(|| nodes.last().unwrap().clone());
            reason = TerminationReason::RootDone;
            return Ok((root.result, reason));
        }
        let root = nodes
            .iter()
            .rev()
            .find(|n| n.id == "root")
            .cloned()
            .unwrap_or_else(|| nodes.last().unwrap().clone());
        Ok((root.result, reason))
    }
}

impl NodeOutcome {
    fn with_err(self, _e: AppError) -> Self {
        self
    }
}

fn strip_fence(s: &str) -> &str {
    let s = s.trim();
    let s = s
        .strip_prefix("```json")
        .or_else(|| s.strip_prefix("```"))
        .unwrap_or(s);
    s.strip_suffix("```").unwrap_or(s).trim()
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let head: String = s.chars().take(max / 2).collect();
        let tail: String = s.chars().skip(s.chars().count() - max / 2).collect();
        format!("{head}…[截断]…{tail}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn toposort_rejects_cycle() {
        let nodes = vec![
            PlanNode {
                id: "a".into(),
                goal: "g".into(),
                tool_hint: String::new(),
                deps: vec!["b".into()],
                validator: String::new(),
                status: NodeStatus::Pending,
                attempts: 0,
                result: String::new(),
            },
            PlanNode {
                id: "b".into(),
                goal: "g".into(),
                tool_hint: String::new(),
                deps: vec!["a".into()],
                validator: String::new(),
                status: NodeStatus::Pending,
                attempts: 0,
                result: String::new(),
            },
        ];
        assert!(toposort(&nodes).is_err());
    }

    #[test]
    fn toposort_orders_deps() {
        let nodes = vec![
            PlanNode {
                id: "root".into(),
                goal: "g".into(),
                tool_hint: String::new(),
                deps: vec!["a".into()],
                validator: String::new(),
                status: NodeStatus::Pending,
                attempts: 0,
                result: String::new(),
            },
            PlanNode {
                id: "a".into(),
                goal: "g".into(),
                tool_hint: String::new(),
                deps: vec![],
                validator: String::new(),
                status: NodeStatus::Pending,
                attempts: 0,
                result: String::new(),
            },
        ];
        let order = toposort(&nodes).unwrap();
        assert_eq!(nodes[order[0]].id, "a");
    }

    #[test]
    fn plan_parse_fenced_json() {
        let text = "```json\n{\"nodes\":[{\"id\":\"n0\",\"goal\":\"x\"},{\"id\":\"root\",\"goal\":\"y\",\"deps\":[\"n0\"]}]}\n```";
        let spec = PlanSpec::parse(text).unwrap();
        assert_eq!(spec.nodes.len(), 2);
    }

    #[test]
    fn plan_parse_rejects_missing_dep() {
        let text = "{\"nodes\":[{\"id\":\"a\",\"goal\":\"x\",\"deps\":[\"zz\"]}]}";
        assert!(PlanSpec::parse(text).is_err());
    }

    #[test]
    fn validator_kinds() {
        let n = |v: &str| PlanNode {
            id: "a".into(),
            goal: "g".into(),
            tool_hint: String::new(),
            deps: vec![],
            validator: v.into(),
            status: NodeStatus::Pending,
            attempts: 0,
            result: String::new(),
        };
        assert!(n("nonempty").validate("hello").is_ok());
        assert!(n("nonempty").validate("  ").is_err());
        assert!(n("json").validate("{\"a\":1}").is_ok());
        assert!(n("json").validate("not json").is_err());
        assert!(n("startswith:OK").validate("OK: done").is_ok());
        assert!(n("").validate("").is_ok());
    }

    #[test]
    fn loop_detector_fires() {
        let mut d = LoopDetector::new();
        for _ in 0..2 {
            assert!(d.observe("t", 1, 1).is_none());
        }
        assert_eq!(d.observe("t", 1, 1), Some(TerminationReason::LoopDetected));
    }

    #[test]
    fn no_progress_detector_fires() {
        let mut d = LoopDetector::new();
        for i in 0..5u64 {
            assert!(d.observe("t", i, 7).is_none());
        }
        // 第 6 次调用时 no_progress 达到 NO_PROGRESS_LIMIT=5，触发 NoProgress
        assert_eq!(d.observe("t", 9, 7), Some(TerminationReason::NoProgress));
    }
}
pub mod route;
