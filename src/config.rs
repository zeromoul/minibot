//! minibot 配置：config.toml + 环境变量覆盖（MINIBOT_ 前缀）。
//! 占位符取值见 README 占位符表；缺省值允许空跑（无 QQ 凭证时仅内部测试模式）。

use serde::{Deserialize, Serialize};
use std::path::Path;

pub const INTENT_GROUP_AND_C2C: u32 = 1 << 25; // GROUP_AT_MESSAGE_CREATE / GROUP_MESSAGE_CREATE(需白名单) / C2C_MESSAGE_CREATE ...
pub const INTENT_INTERACTION: u32 = 1 << 26; // INTERACTION_CREATE（按钮/快捷菜单/反馈/授权等互动事件）
pub const INTENT_DIRECT_MESSAGE: u32 = 1 << 12;
pub const INTENT_PUBLIC_GUILD_MESSAGES: u32 = 1 << 30;

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Config {
    #[serde(default)]
    pub qq: QqCfg,
    #[serde(default)]
    pub llm: LlmCfg,
    #[serde(default)]
    pub memory: MemCfg,
    #[serde(default)]
    pub agent: AgentCfg,
    #[serde(default)]
    pub mcp: Vec<McpServerCfg>,
    #[serde(default)]
    pub guard: GuardCfg,
    #[serde(default)]
    pub log: LogCfg,
    #[serde(default)]
    pub skills: SkillsCfg,
}

impl Default for Config {
    /// 默认值必须与「文件里什么都不写」完全一致：直接反序列化空表，
    /// 走一遍 serde 的 `#[serde(default = "...")]`。否则 `derive(Default)`
    /// 会给出 u32=0 / String="" 的裸零值，和真实默认值对不上（脏 diff + 校验误报）。
    fn default() -> Self {
        toml::from_str("").expect("Config 的 serde 默认值必须可构造")
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct QqCfg {
    #[serde(default)]
    pub app_id: String,
    #[serde(default)]
    pub app_secret: String,
    /// true = 沙箱 https://sandbox.api.sgroup.qq.com；false = 生产 https://api.sgroup.qq.com
    #[serde(default = "d_true")]
    pub sandbox: bool,
    /// WebSocket intents 位或组合（默认：群/单聊 at 事件）
    #[serde(default = "d_intents")]
    pub intents: u32,
    /// 心跳间隔毫秒（若 Hello 未给则用此值）
    #[serde(default = "d_heartbeat")]
    pub heartbeat_ms: u64,
    /// 用户白名单（openid）；空 = 允许所有人。未授权：C2C 回提示、群静默。
    #[serde(default)]
    pub allow_from: Vec<String>,
    /// 文本回复格式：plain = msg_type 0 纯文本；markdown = msg_type 2 富文本（需平台权限）
    #[serde(default)]
    pub msg_format: String,
    /// 收到消息即回执的提示语；空 = 关闭（nanobot ackMessage 同款）
    #[serde(default = "d_ack")]
    pub ack_message: String,
    /// 入站附件保存目录
    #[serde(default = "d_media_dir")]
    pub media_dir: String,
}
fn d_ack() -> String {
    "⏳ 处理中…".into()
}
fn d_media_dir() -> String {
    crate::service::home_path("sandbox/attachments")
}
impl Default for QqCfg {
    fn default() -> Self {
        Self {
            app_id: String::new(),
            app_secret: String::new(),
            sandbox: d_true(),
            intents: d_intents(),
            heartbeat_ms: d_heartbeat(),
            allow_from: Vec::new(),
            msg_format: String::new(),
            ack_message: d_ack(),
            media_dir: d_media_dir(),
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct LlmCfg {
    /// OpenAI 兼容接口，如 https://api.deepseek.com/v1  [TARGET=LLM_API_BASE]
    #[serde(default)]
    pub api_base: String,
    #[serde(default)]
    pub api_key: String,
    /// 供应商名（自由文本）：openai / deepseek / qwen / anthropic / gemini …
    /// 只用于显示与「推断默认协议」，写错也不影响运行（未知名字按 chat 处理）。
    #[serde(default = "d_provider")]
    pub provider: String,
    /// 线协议：chat（OpenAI Chat Completions）/ responses / anthropic / gemini。
    /// 留空 = 按 provider + model 推断（推理模型走 responses，其余 chat）。
    #[serde(default)]
    pub protocol: String,
    /// 主协议失败时依次尝试的备用协议（HTTP 400/404/405/415/422 视为「协议不匹配」）。
    /// 例：["chat"]；留空 = 只用主协议（Responses 主协议会自动补 chat 兜底）。
    #[serde(default)]
    pub protocol_fallback: Vec<String>,
    /// Anthropic `anthropic-version` 头；留空用内置默认（2023-06-01）
    #[serde(default)]
    pub api_version: String,
    /// 思考强度：留空 = 不发任何思考参数（供应商默认）；off / low / medium / high，
    /// 或纯数字 = 思考预算 tokens（anthropic budget_tokens / gemini thinkingBudget）。
    /// chat 发 `reasoning_effort`，responses 发 `reasoning.effort`。
    /// 可用档位随协议不同（见 README「思考强度」表），`config check` 会校验。
    #[serde(default)]
    pub reasoning: String,
    /// 小模型（摘要 / 记忆蒸馏 / 意图分类）的思考强度；留空 = 跟 `reasoning` 一致。
    /// 摘要类调用不需要深度思考，给 small_model 降档能省一大截预算。
    #[serde(default)]
    pub reasoning_small: String,
    #[serde(default = "d_model")]
    pub model: String,
    #[serde(default = "d_small_model")]
    pub small_model: String,
    /// 嵌入模型（OpenAI 兼容 /embeddings）；留空则用本地哈希向量兜底
    #[serde(default)]
    pub embed_model: String,
    /// 嵌入服务地址（可与 LLM 不同供应商）；留空回落 api_base
    #[serde(default)]
    pub embed_api_base: String,
    /// 嵌入服务密钥；留空回落 api_key
    #[serde(default)]
    pub embed_api_key: String,
    /// 出站代理（如 http://127.0.0.1:7890）；空 = 直连（不读系统代理）
    #[serde(default)]
    pub proxy: String,
    #[serde(default = "d_max_tokens")]
    pub max_tokens: u32,
    #[serde(default = "d_temp")]
    pub temperature: f32,
    /// 工具循环单次请求的提示词字符预算（估算）；超出则丢弃最旧的工具轮组，防上游 400 上下文溢出
    #[serde(default = "d_max_prompt_chars")]
    pub max_prompt_chars: usize,
    /// 预算字段名：留空 = 按供应商契约自动（星火整族用 max_completion_tokens，其余 max_tokens）。
    /// 想覆盖就写 max_tokens / max_completion_tokens（供应商新增或改名型号时不用改代码）。
    #[serde(default)]
    pub token_field: String,
    /// 原生思考开关形态：留空 = 自动（按供应商 + 已知模型规则）。
    /// 可选 thinking_type（`{"thinking":{"type":…}}`）/ enable_thinking（`{"enable_thinking":bool}`）/
    /// effort（只发 `reasoning_effort`）/ none（不发任何思考参数）。
    #[serde(default)]
    pub thinking: String,
    /// 是否发送 temperature：留空 = 自动（按供应商契约与模型规则）；on / off 强制。
    #[serde(default)]
    pub temperature_policy: String,
}
/// 实际生效的协议名（`[llm].protocol` 留空时按供应商推断）。
pub fn resolved_protocol(cfg: &LlmCfg) -> &'static str {
    if cfg.protocol.trim().is_empty() {
        crate::llm::provider::model_preferred_protocol(&cfg.provider, &cfg.model)
            .unwrap_or_else(|| crate::llm::provider::vendor_default_protocol(&cfg.provider))
    } else {
        // 显式配置：与 PROTOCOLS 里同名的那一项（未知值原样返回其静态占位）
        let p = cfg.protocol.trim().to_ascii_lowercase();
        crate::llm::provider::PROTOCOLS
            .iter()
            .find(|c| **c == p)
            .copied()
            .unwrap_or("chat")
    }
}

impl Default for LlmCfg {
    fn default() -> Self {
        Self {
            api_base: String::new(),
            api_key: String::new(),
            provider: d_provider(),
            protocol: String::new(),
            protocol_fallback: Vec::new(),
            api_version: String::new(),
            reasoning: String::new(),
            reasoning_small: String::new(),
            token_field: String::new(),
            thinking: String::new(),
            temperature_policy: String::new(),
            model: d_model(),
            small_model: d_small_model(),
            embed_model: String::new(),
            embed_api_base: String::new(),
            embed_api_key: String::new(),
            proxy: String::new(),
            max_tokens: d_max_tokens(),
            temperature: d_temp(),
            max_prompt_chars: d_max_prompt_chars(),
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct MemCfg {
    /// 短期窗口最多保留消息条数（超出触发摘要压缩）
    #[serde(default = "d_short_max")]
    pub short_max_msgs: usize,
    /// 摘要触发阈值（条数比例）
    #[serde(default = "d_summ_ratio")]
    pub summarize_at_ratio: f32,
    /// 长期记忆容量上限（条数；超出按遗忘评分淘汰归档）
    #[serde(default = "d_lt_max")]
    pub long_max_items: usize,
    /// 遗忘评分半衰期（小时）
    #[serde(default = "d_half_life")]
    pub forget_half_life_hours: f64,
    /// 已投递 Agent 信封保留天数（超过即清除，防 agent_messages 无限膨胀）
    #[serde(default = "d_msg_retention")]
    pub msg_retention_days: u32,
    /// 已终结任务保留天数（tasks+plan_nodes，超过即清除）
    #[serde(default = "d_task_retention")]
    pub task_retention_days: u32,
    /// 空闲自动压缩阈值（分钟）：会话超过该时长无新消息且未压缩条数
    /// ≥ idle_compress_min_msgs 时触发摘要压缩（nanobot AutoCompact 同款；
    /// 0 = 禁用）
    #[serde(default = "d_idle_compress_minutes")]
    pub idle_compress_minutes: u64,
    /// 空闲压缩的最小未压缩消息数（低于此数不值得压）
    #[serde(default = "d_idle_compress_min_msgs")]
    pub idle_compress_min_msgs: usize,
    /// Dream 式沉淀周期（分钟）：周期性把近期会话摘要/记忆蒸馏进长期记忆
    /// （0 = 禁用）
    #[serde(default = "d_dream_minutes")]
    pub dream_minutes: u64,
    /// 人格规则 reviewed_at 超过该天数且未被引用 → 降权（移入 Forgotten Rules）
    #[serde(default = "d_persona_forget")]
    pub persona_forget_days: u32,
    /// 降权后仍超过该天数未被引用 → 整条删除
    #[serde(default = "d_persona_drop")]
    pub persona_drop_days: u32,
    #[serde(default = "d_dbpath")]
    pub db_path: String,
}
impl Default for MemCfg {
    fn default() -> Self {
        Self {
            short_max_msgs: d_short_max(),
            summarize_at_ratio: d_summ_ratio(),
            long_max_items: d_lt_max(),
            msg_retention_days: d_msg_retention(),
            task_retention_days: d_task_retention(),
            idle_compress_minutes: d_idle_compress_minutes(),
            idle_compress_min_msgs: d_idle_compress_min_msgs(),
            dream_minutes: d_dream_minutes(),
            persona_forget_days: d_persona_forget(),
            persona_drop_days: d_persona_drop(),
            forget_half_life_hours: d_half_life(),
            db_path: d_dbpath(),
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct AgentCfg {
    /// ReAct 最大轮数
    #[serde(default = "d_max_steps")]
    pub max_react_steps: usize,
    /// 单工具执行超时（秒）
    #[serde(default = "d_tool_timeout")]
    pub tool_timeout_secs: u64,
    /// 直答模式的工具调用轮数上限（nanobot max_tool_iterations 同款，默认 200）：
    /// 到顶后不再给工具，强制模型基于已有证据收尾，而不是硬截断。
    #[serde(default = "d_direct_rounds")]
    pub max_direct_tool_rounds: usize,
    /// 最大并发子 Agent 数
    #[serde(default = "d_max_sub")]
    pub max_subagents: usize,
    /// Planner 同层节点最大并发数（1 = 串行执行）
    #[serde(default = "d_max_parallel")]
    pub max_parallel_nodes: usize,
    /// Read 类工具全局并发上限
    #[serde(default = "d_max_read")]
    pub max_read_concurrency: usize,
    /// 子 Agent 硬中断后残留清理宽限（秒）
    #[serde(default = "d_kill_grace")]
    pub kill_grace_secs: u64,
    /// 自进化：每 N 次任务成功触发一次蒸馏/技能归纳
    #[serde(default = "d_evolve_every")]
    pub evolve_every_tasks: u32,
    /// heartbeat 巡检间隔（分钟，0=禁用）：读 heartbeat_file 执行 Active Tasks，
    /// 结果经「值得通知」评估后才投递最近活跃会话（nanobot heartbeat 同款）
    #[serde(default = "d_hb_minutes")]
    pub heartbeat_minutes: u64,
    /// heartbeat 任务清单文件路径（含 "## Active Tasks" 段）
    #[serde(default = "d_hb_file")]
    pub heartbeat_file: String,
    /// 禁用的技能名（按目录名匹配；技能只认目录制 `<root>/<name>/SKILL.md`）
    #[serde(default)]
    pub disabled_skills: Vec<String>,
}
impl Default for AgentCfg {
    fn default() -> Self {
        Self {
            max_react_steps: d_max_steps(),
            tool_timeout_secs: d_tool_timeout(),
            max_direct_tool_rounds: d_direct_rounds(),
            max_subagents: d_max_sub(),
            max_parallel_nodes: d_max_parallel(),
            max_read_concurrency: d_max_read(),
            kill_grace_secs: d_kill_grace(),
            evolve_every_tasks: d_evolve_every(),
            heartbeat_minutes: d_hb_minutes(),
            heartbeat_file: d_hb_file(),
            disabled_skills: Vec::new(),
        }
    }
}

/// 技能配置（`[skills]`）。
///
/// 技能**只认目录制**：`<root>/<name>/SKILL.md`。两层来源，同名以 workspace 优先：
/// workspace = `dir`，builtin = `builtin_dir`（空串=关闭）。
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct SkillsCfg {
    /// workspace 技能根目录（默认 `<home>/skills`；`MINIBOT_SKILLS_DIR` 覆盖）
    #[serde(default = "d_skills_dir")]
    pub dir: String,
    /// builtin 技能根目录（默认 `<home>/skills-builtin`；`MINIBOT_SKILLS_BUILTIN` 覆盖；空串关闭）
    #[serde(default = "d_skills_builtin")]
    pub builtin_dir: String,
    /// 按 frontmatter `requires.bins/env` 过滤缺依赖的技能
    #[serde(default = "d_skills_check")]
    pub check_requirements: bool,
}

impl Default for SkillsCfg {
    /// 与「文件里什么都不写」一致：走一遍 serde 默认值。
    fn default() -> Self {
        toml::from_str("").expect("SkillsCfg 的 serde 默认值必须可构造")
    }
}

fn d_skills_dir() -> String {
    crate::service::home_path("skills")
}

fn d_skills_builtin() -> String {
    crate::service::home_path("skills-builtin")
}

fn d_skills_check() -> bool {
    true
}

/// 日志分流配置（`[log]`）。
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct LogCfg {
    /// 按模块分流成多文件；`false` 回到单文件 `minibot.log`（一行回退）。
    #[serde(default = "d_log_split")]
    pub split: bool,
    /// 全局级别地板（`RUST_LOG` 存在时以后者为准）。
    #[serde(default = "d_log_level")]
    pub level: String,
    /// `error.log` 收录门槛：warn | error。
    #[serde(default = "d_log_error_level")]
    pub error_level: String,
    /// 每个流最多保留多少个按天文件（映射 `max_log_files`）。
    #[serde(default = "d_log_keep_days")]
    pub keep_days: usize,
    /// 超过这么多天的按天文件自动压成 `.gz`（0=不压缩）。
    #[serde(default = "d_log_gz_after")]
    pub gz_after_days: u64,
    /// 同 target 同级别 WARN/ERROR 的折叠窗口（秒，0=关闭折叠）。
    #[serde(default = "d_log_dedupe")]
    pub dedupe_window_secs: u64,
    /// 按流覆盖级别：main / qq / llm / agent / cron。
    #[serde(default = "d_log_streams")]
    pub streams: std::collections::BTreeMap<String, String>,
}

impl Default for LogCfg {
    /// 与「文件里什么都不写」一致：走一遍 serde 默认值，避免裸零值。
    fn default() -> Self {
        toml::from_str("").expect("LogCfg 的 serde 默认值必须可构造")
    }
}

fn d_log_split() -> bool {
    true
}

fn d_log_level() -> String {
    "info".into()
}

fn d_log_error_level() -> String {
    "warn".into()
}

fn d_log_keep_days() -> usize {
    14
}

fn d_log_gz_after() -> u64 {
    3
}

fn d_log_dedupe() -> u64 {
    60
}

/// 默认按流级别：本 crate 各模块沿用历史的 `minibot=debug`，cron 只留 info。
fn d_log_streams() -> std::collections::BTreeMap<String, String> {
    [
        ("main", "debug"),
        ("qq", "debug"),
        ("llm", "debug"),
        ("agent", "debug"),
        ("cron", "info"),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v.to_string()))
    .collect()
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct McpServerCfg {
    pub name: String,
    /// "stdio" 或 "http"
    #[serde(default = "d_stdio")]
    pub transport: String,
    /// stdio: 命令行；http: URL
    pub command: Option<String>,
    pub url: Option<String>,
    #[serde(default)]
    pub args: Vec<String>,
    /// 授权策略：read-only（只放行只读工具）/ ask（首次确认，可批量授权）/ full（零确认）。
    #[serde(default = "d_trust")]
    pub trust: String,
    /// 预授权白名单（免确认；支持尾部 `*` 前缀匹配）。
    #[serde(default)]
    pub allow_tools: Vec<String>,
    /// 拒绝名单（优先于 allow 与任何 grant；支持尾部 `*`）。
    #[serde(default)]
    pub deny_tools: Vec<String>,
}

/// MCP 授权策略默认值：首次确认（保守但不烦人）。
fn d_trust() -> String {
    "ask".into()
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct GuardCfg {
    /// 允许 shell 工具执行的目录（受限白名单；绝对路径）
    #[serde(default = "d_shell_dirs")]
    pub shell_allow_dirs: Vec<String>,
    /// 精确文件授权（只放行该文件本身，绝不升级为其所在目录）。
    #[serde(default)]
    pub shell_allow_files: Vec<String>,
    /// 允许使用 shell 等管理员工具的 QQ openid 白名单（空 = 无人可用 shell，安全默认）
    #[serde(default)]
    pub admin_openids: Vec<String>,
    /// 每用户每分钟最大回复条数（熔断）
    #[serde(default = "d_rate")]
    pub rate_limit_per_min: u32,
    /// 敏感工具需要确认的命令前缀白名单（空 = 全部禁 shell 外发）
    #[serde(default)]
    pub sensitive_tools: Vec<String>,
}
impl Default for GuardCfg {
    fn default() -> Self {
        Self {
            shell_allow_dirs: d_shell_dirs(),
            shell_allow_files: Vec::new(),
            admin_openids: Vec::new(),
            rate_limit_per_min: d_rate(),
            sensitive_tools: Vec::new(),
        }
    }
}

fn d_true() -> bool {
    true
}
fn d_intents() -> u32 {
    INTENT_GROUP_AND_C2C | INTENT_INTERACTION
}
fn d_heartbeat() -> u64 {
    45_000
}
fn d_model() -> String {
    "deepseek-chat".into()
}
fn d_small_model() -> String {
    "deepseek-chat".into()
}
fn d_max_tokens() -> u32 {
    4096
}

fn d_temp() -> f32 {
    0.6
}

fn d_max_prompt_chars() -> usize {
    80_000
}
fn d_provider() -> String {
    crate::llm::provider::DEFAULT_PROVIDER.to_string()
}
fn d_short_max() -> usize {
    24
}
fn d_idle_compress_minutes() -> u64 {
    15
}
fn d_idle_compress_min_msgs() -> usize {
    20
}
fn d_dream_minutes() -> u64 {
    360
}
fn d_persona_forget() -> u32 {
    90
}
fn d_persona_drop() -> u32 {
    180
}
fn d_summ_ratio() -> f32 {
    0.75
}
fn d_lt_max() -> usize {
    5000
}
fn d_half_life() -> f64 {
    168.0
} // 7 天
fn d_dbpath() -> String {
    crate::service::home_path("minibot.db")
}

/// shell 工作目录白名单默认值：`<home>/sandbox`（绝对路径，单值）。
fn d_shell_dirs() -> Vec<String> {
    vec![crate::service::home_path("sandbox")]
}
fn d_msg_retention() -> u32 {
    7
}
fn d_task_retention() -> u32 {
    30
}
fn d_max_steps() -> usize {
    12
}

/// 直答工具轮数默认值：200（与 nanobot `agents.defaults.max_tool_iterations` 一致）。
fn d_direct_rounds() -> usize {
    200
}
fn d_tool_timeout() -> u64 {
    30
}
fn d_max_sub() -> usize {
    4
}

fn d_max_parallel() -> usize {
    4
}

fn d_max_read() -> usize {
    4
}

fn d_hb_minutes() -> u64 {
    30
}

fn d_hb_file() -> String {
    crate::service::home_path("HEARTBEAT.md")
}
fn d_kill_grace() -> u64 {
    3
}
fn d_evolve_every() -> u32 {
    5
}
fn d_stdio() -> String {
    "stdio".into()
}
fn d_rate() -> u32 {
    20
}

// ─────────────────────────────────────────────────────────────────────────────
// 校验问题模型（对齐 nanobot ConfigIssue：逐字段定位，错误与警告分开）
// ─────────────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IssueLevel {
    /// 阻断启动
    Error,
    /// 提示但继续运行
    Warn,
}

#[derive(Debug, Clone)]
pub struct ConfigIssue {
    /// 字段路径，如 `llm.api_key`
    pub path: String,
    pub msg: String,
    pub level: IssueLevel,
}

impl ConfigIssue {
    pub fn error(path: impl Into<String>, msg: impl Into<String>) -> Self {
        Self {
            path: path.into(),
            msg: msg.into(),
            level: IssueLevel::Error,
        }
    }

    pub fn warn(path: impl Into<String>, msg: impl Into<String>) -> Self {
        Self {
            path: path.into(),
            msg: msg.into(),
            level: IssueLevel::Warn,
        }
    }

    pub fn is_error(&self) -> bool {
        self.level == IssueLevel::Error
    }
}

impl std::fmt::Display for ConfigIssue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let tag = if self.is_error() { "错误" } else { "警告" };
        write!(f, "[{tag}] {}: {}", self.path, self.msg)
    }
}

/// 加载失败的分类（对齐 nanobot ConfigLoadError.kind）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigKind {
    /// 读不到文件（权限/磁盘）
    Io,
    /// TOML 语法错
    Parse,
    /// 字段值不合法
    Schema,
    /// `${ENV}` 引用的环境变量未设置
    Env,
}

impl std::fmt::Display for ConfigKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            ConfigKind::Io => "io",
            ConfigKind::Parse => "parse",
            ConfigKind::Schema => "schema",
            ConfigKind::Env => "env",
        })
    }
}

#[derive(Debug, Clone)]
pub struct ConfigLoadError {
    pub kind: ConfigKind,
    pub summary: String,
    pub issues: Vec<ConfigIssue>,
}

impl ConfigLoadError {
    fn new(kind: ConfigKind, summary: impl Into<String>) -> Self {
        Self {
            kind,
            summary: summary.into(),
            issues: Vec::new(),
        }
    }

    fn with_issues(mut self, issues: Vec<ConfigIssue>) -> Self {
        self.issues = issues;
        self
    }

    /// 只包含阻断级问题（用于决定是否拒绝启动）
    pub fn errors(&self) -> Vec<&ConfigIssue> {
        self.issues.iter().filter(|i| i.is_error()).collect()
    }
}

impl std::fmt::Display for ConfigLoadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.summary)?;
        for issue in &self.issues {
            write!(f, "\n  - {issue}")?;
        }
        Ok(())
    }
}

impl std::error::Error for ConfigLoadError {}

// ─────────────────────────────────────────────────────────────────────────────
// 加载 / 校验 / 保存
// ─────────────────────────────────────────────────────────────────────────────

/// `${VAR}` 占位符：**只在此处于内存中解析一次，绝不回写盘**（nanobot 同款），
/// 所以「改配置」不会把密钥明文落盘。
fn expand_env_scalar(raw: &str, path: &str, issues: &mut Vec<ConfigIssue>) -> String {
    if !raw.contains("${") {
        return raw.to_string();
    }
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(start) = rest.find("${") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        match after.find('}') {
            Some(end) => {
                let name = after[..end].trim();
                match std::env::var(name) {
                    Ok(v) => out.push_str(&v),
                    Err(_) => issues.push(ConfigIssue::error(
                        path,
                        format!("引用的环境变量 {name} 未设置"),
                    )),
                }
                rest = &after[end + 1..];
            }
            None => {
                // 没有闭合括号：原样保留并提示
                issues.push(ConfigIssue::error(path, "`${` 之后缺少 `}`，占位符不完整"));
                out.push_str(&rest[start..]);
                rest = "";
            }
        }
    }
    out.push_str(rest);
    out
}

fn expand_env_value(value: &mut toml::Value, path: &str, issues: &mut Vec<ConfigIssue>) {
    match value {
        toml::Value::String(s) => {
            let expanded = expand_env_scalar(s, path, issues);
            *s = expanded;
        }
        toml::Value::Array(items) => {
            for (idx, item) in items.iter_mut().enumerate() {
                let child = if path.is_empty() {
                    format!("[{idx}]")
                } else {
                    format!("{path}[{idx}]")
                };
                expand_env_value(item, &child, issues);
            }
        }
        toml::Value::Table(table) => {
            for (key, item) in table.iter_mut() {
                let child = if path.is_empty() {
                    key.clone()
                } else {
                    format!("{path}.{key}")
                };
                expand_env_value(item, &child, issues);
            }
        }
        _ => {}
    }
}

/// 环境变量覆盖（显式列出的键；解析失败报字段级错误，而不是静默忽略）
fn apply_env_overrides(cfg: &mut Config, issues: &mut Vec<ConfigIssue>) {
    fn set_str(target: &mut String, var: &str) {
        if let Ok(v) = std::env::var(var)
            && !v.is_empty()
        {
            *target = v;
        }
    }
    fn set_list(target: &mut Vec<String>, var: &str) {
        if let Ok(v) = std::env::var(var) {
            *target = v
                .split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect();
        }
    }
    fn set_num<T: std::str::FromStr>(
        target: &mut T,
        var: &str,
        path: &str,
        issues: &mut Vec<ConfigIssue>,
    ) {
        if let Ok(v) = std::env::var(var) {
            match v.trim().parse::<T>() {
                Ok(n) => *target = n,
                Err(_) => issues.push(ConfigIssue::error(
                    path,
                    format!("环境变量 {var}={v} 不是合法数值"),
                )),
            }
        }
    }
    fn set_bool(target: &mut bool, var: &str, path: &str, issues: &mut Vec<ConfigIssue>) {
        if let Ok(v) = std::env::var(var) {
            match v.trim().to_ascii_lowercase().as_str() {
                "1" | "true" | "yes" | "on" => *target = true,
                "0" | "false" | "no" | "off" => *target = false,
                _ => issues.push(ConfigIssue::error(
                    path,
                    format!("环境变量 {var}={v} 不是合法布尔值（true/false）"),
                )),
            }
        }
    }

    set_str(&mut cfg.qq.app_id, "MINIBOT_QQ_APPID");
    set_str(&mut cfg.qq.app_secret, "MINIBOT_QQ_APPSECRET");
    set_bool(
        &mut cfg.qq.sandbox,
        "MINIBOT_QQ_SANDBOX",
        "qq.sandbox",
        issues,
    );
    set_num(
        &mut cfg.qq.intents,
        "MINIBOT_QQ_INTENTS",
        "qq.intents",
        issues,
    );
    set_list(&mut cfg.qq.allow_from, "MINIBOT_QQ_ALLOW_FROM");
    set_str(&mut cfg.qq.msg_format, "MINIBOT_QQ_MSG_FORMAT");
    set_str(&mut cfg.qq.media_dir, "MINIBOT_QQ_MEDIA_DIR");

    set_str(&mut cfg.llm.api_base, "MINIBOT_LLM_API_BASE");
    set_str(&mut cfg.llm.api_key, "MINIBOT_LLM_API_KEY");
    set_str(&mut cfg.llm.provider, "MINIBOT_LLM_PROVIDER");
    set_str(&mut cfg.llm.protocol, "MINIBOT_LLM_PROTOCOL");
    set_list(
        &mut cfg.llm.protocol_fallback,
        "MINIBOT_LLM_PROTOCOL_FALLBACK",
    );
    set_str(&mut cfg.llm.api_version, "MINIBOT_LLM_API_VERSION");
    set_str(&mut cfg.llm.reasoning, "MINIBOT_LLM_REASONING");
    set_str(&mut cfg.llm.reasoning_small, "MINIBOT_LLM_REASONING_SMALL");
    set_str(&mut cfg.llm.token_field, "MINIBOT_LLM_TOKEN_FIELD");
    set_str(&mut cfg.llm.thinking, "MINIBOT_LLM_THINKING");
    set_str(
        &mut cfg.llm.temperature_policy,
        "MINIBOT_LLM_TEMPERATURE_POLICY",
    );
    set_str(&mut cfg.llm.model, "MINIBOT_LLM_MODEL");
    set_str(&mut cfg.llm.small_model, "MINIBOT_LLM_SMALL_MODEL");
    set_str(&mut cfg.llm.embed_model, "MINIBOT_LLM_EMBED_MODEL");
    set_str(&mut cfg.llm.proxy, "MINIBOT_LLM_PROXY");
    set_num(
        &mut cfg.llm.max_prompt_chars,
        "MINIBOT_LLM_MAX_PROMPT_CHARS",
        "llm.max_prompt_chars",
        issues,
    );

    set_str(&mut cfg.memory.db_path, "MINIBOT_DB_PATH");

    set_num(
        &mut cfg.agent.max_subagents,
        "MINIBOT_MAX_SUBAGENTS",
        "agent.max_subagents",
        issues,
    );
    set_num(
        &mut cfg.agent.max_parallel_nodes,
        "MINIBOT_MAX_PARALLEL_NODES",
        "agent.max_parallel_nodes",
        issues,
    );
    set_num(
        &mut cfg.agent.heartbeat_minutes,
        "MINIBOT_HEARTBEAT_MINUTES",
        "agent.heartbeat_minutes",
        issues,
    );
    set_num(
        &mut cfg.agent.max_direct_tool_rounds,
        "MINIBOT_MAX_DIRECT_ROUNDS",
        "agent.max_direct_tool_rounds",
        issues,
    );

    set_list(
        &mut cfg.guard.shell_allow_files,
        "MINIBOT_SHELL_ALLOW_FILES",
    );
    set_list(&mut cfg.guard.admin_openids, "MINIBOT_ADMIN_OPENIDS");
    set_bool(&mut cfg.log.split, "MINIBOT_LOG_SPLIT", "log.split", issues);
    set_str(&mut cfg.log.level, "MINIBOT_LOG_LEVEL");
    set_str(&mut cfg.log.error_level, "MINIBOT_LOG_ERROR_LEVEL");
    set_num(
        &mut cfg.log.keep_days,
        "MINIBOT_LOG_KEEP_DAYS",
        "log.keep_days",
        issues,
    );
    set_num(
        &mut cfg.log.gz_after_days,
        "MINIBOT_LOG_GZ_AFTER_DAYS",
        "log.gz_after_days",
        issues,
    );
    set_num(
        &mut cfg.log.dedupe_window_secs,
        "MINIBOT_LOG_DEDUPE_SECS",
        "log.dedupe_window_secs",
        issues,
    );
    set_num(
        &mut cfg.guard.rate_limit_per_min,
        "MINIBOT_RATE_LIMIT",
        "guard.rate_limit_per_min",
        issues,
    );
    set_str(&mut cfg.skills.dir, "MINIBOT_SKILLS_DIR");
    set_str(&mut cfg.skills.builtin_dir, "MINIBOT_SKILLS_BUILTIN");
    set_bool(
        &mut cfg.skills.check_requirements,
        "MINIBOT_SKILLS_CHECK",
        "skills.check_requirements",
        issues,
    );
    set_list(&mut cfg.agent.disabled_skills, "MINIBOT_DISABLED_SKILLS");
}

impl Config {
    /// 逐字段校验，返回全部问题（错误 + 警告），不再「首个错误即返回」。
    pub fn check(&self) -> Vec<ConfigIssue> {
        let mut issues = Vec::new();

        // 技能：目录制 <root>/<name>/SKILL.md；workspace 必填、builtin 可关
        if self.skills.dir.trim().is_empty() {
            issues.push(ConfigIssue::error(
                "skills.dir",
                "技能目录不能为空（写 `<home>/skills` 或绝对路径）",
            ));
        } else if !std::path::Path::new(&self.skills.dir).is_absolute() {
            issues.push(ConfigIssue::warn(
                "skills.dir",
                format!("建议写绝对路径：{}", self.skills.dir),
            ));
        }
        if !self.skills.builtin_dir.trim().is_empty() {
            if !std::path::Path::new(&self.skills.builtin_dir).is_absolute() {
                issues.push(ConfigIssue::warn(
                    "skills.builtin_dir",
                    format!("建议写绝对路径：{}", self.skills.builtin_dir),
                ));
            }
            if self.skills.builtin_dir == self.skills.dir {
                issues.push(ConfigIssue::warn(
                    "skills.builtin_dir",
                    "与 skills.dir 相同：两层来源会退化成一层",
                ));
            }
        }
        {
            let mut seen = std::collections::HashSet::new();
            for name in &self.agent.disabled_skills {
                if name.trim().is_empty() {
                    issues.push(ConfigIssue::warn(
                        "agent.disabled_skills",
                        "存在空字符串项，已忽略",
                    ));
                } else if !seen.insert(name.clone()) {
                    issues.push(ConfigIssue::warn(
                        "agent.disabled_skills",
                        format!("重复项：{name}"),
                    ));
                }
            }
        }

        // 日志分流：级别写法、保留天数、流名白名单
        if !crate::logging::is_valid_level(&self.log.level) {
            issues.push(ConfigIssue::error(
                "log.level",
                format!(
                    "写法非法：{:?}（可选 off/error/warn/info/debug/trace）",
                    self.log.level
                ),
            ));
        }
        if !matches!(
            self.log.error_level.trim().to_ascii_lowercase().as_str(),
            "warn" | "warning" | "error"
        ) {
            issues.push(ConfigIssue::error(
                "log.error_level",
                "必须是 warn 或 error（error.log 收录门槛）",
            ));
        }
        if self.log.keep_days == 0 || self.log.keep_days > 365 {
            issues.push(ConfigIssue::error(
                "log.keep_days",
                format!("必须在 1..=365 之间：{}", self.log.keep_days),
            ));
        }
        const LOG_STREAMS: [&str; 5] = ["main", "qq", "llm", "agent", "cron"];
        for (name, level) in &self.log.streams {
            if !LOG_STREAMS.contains(&name.as_str()) {
                issues.push(ConfigIssue::error(
                    format!("log.streams.{name}"),
                    format!("未知的日志流：{name}（可选 {}）", LOG_STREAMS.join(" / ")),
                ));
            }
            if !crate::logging::is_valid_level(level) {
                issues.push(ConfigIssue::error(
                    format!("log.streams.{name}"),
                    format!("级别写法非法：{level:?}"),
                ));
            }
        }
        if self.log.gz_after_days > 0 && self.log.gz_after_days >= self.log.keep_days as u64 {
            issues.push(ConfigIssue::warn(
                "log.gz_after_days",
                format!(
                    "压缩阈值 {} 天不小于保留期 {} 天，旧文件会在压缩前先被删掉",
                    self.log.gz_after_days, self.log.keep_days
                ),
            ));
        }
        if self.log.dedupe_window_secs > 3600 {
            issues.push(ConfigIssue::warn(
                "log.dedupe_window_secs",
                "折叠窗口超过 1 小时，告警容易被压太久看不到",
            ));
        }
        if !self.log.split && !self.log.streams.is_empty() {
            issues.push(ConfigIssue::warn(
                "log.streams",
                "split = false 时按流级别不生效（只写单文件 minibot.log）",
            ));
        }

        // LLM：运行必需。协议是硬约束（决定请求/响应形态），供应商名只是标签。
        let protocol = if self.llm.protocol.trim().is_empty() {
            crate::llm::provider::model_preferred_protocol(&self.llm.provider, &self.llm.model)
                .unwrap_or_else(|| {
                    crate::llm::provider::vendor_default_protocol(&self.llm.provider)
                })
        } else {
            self.llm.protocol.trim()
        };
        let family = crate::llm::provider::for_protocol(protocol, &self.llm.provider);
        if family.is_none() {
            issues.push(ConfigIssue::error(
                "llm.protocol",
                format!(
                    "不认识：{}（可选 {}）",
                    protocol,
                    crate::llm::provider::PROTOCOLS.join(" / ")
                ),
            ));
        } else if self.llm.protocol.trim().is_empty()
            && !crate::llm::provider::known_vendor(&self.llm.provider)
        {
            issues.push(ConfigIssue::warn(
                "llm.provider",
                format!(
                    "未知供应商 {}，按 {} 协议处理（协议不同的供应商请显式写 [llm].protocol）",
                    self.llm.provider, protocol
                ),
            ));
        }
        // 协议回退链：每一项必须是认识的协议名，且与主协议不同、不超过 2 个
        if self.llm.protocol_fallback.len() > 2 {
            issues.push(ConfigIssue::warn(
                "llm.protocol_fallback",
                format!(
                    "配了 {} 个备用协议，只取前两个（回退太多次会让一次发言等很久）",
                    self.llm.protocol_fallback.len()
                ),
            ));
        }
        let primary = crate::llm::provider::canonical_protocol(protocol).unwrap_or("chat");
        let mut seen: Vec<&'static str> = vec![primary];
        for (idx, f) in self.llm.protocol_fallback.iter().enumerate().take(2) {
            match crate::llm::provider::canonical_protocol(f) {
                None => issues.push(ConfigIssue::error(
                    format!("llm.protocol_fallback[{idx}]"),
                    format!(
                        "不认识：{}（可选 {}）",
                        f,
                        crate::llm::provider::PROTOCOLS.join(" / ")
                    ),
                )),
                Some(p) if seen.contains(&p) => issues.push(ConfigIssue::warn(
                    format!("llm.protocol_fallback[{idx}]"),
                    format!("与主协议或前面的备用项重复（{p}），会被跳过"),
                )),
                Some(p) => seen.push(p),
            }
        }
        // 型号无关的三个逃生门：值写错会静默无效，所以在这里挡住
        for (field, raw, allowed) in [
            (
                "llm.token_field",
                self.llm.token_field.as_str(),
                &["max_tokens", "max_completion_tokens"][..],
            ),
            (
                "llm.thinking",
                self.llm.thinking.as_str(),
                &["thinking_type", "enable_thinking", "effort", "none"][..],
            ),
            (
                "llm.temperature_policy",
                self.llm.temperature_policy.as_str(),
                &["on", "off"][..],
            ),
        ] {
            let v = raw.trim();
            if !v.is_empty() && !allowed.iter().any(|a| a.eq_ignore_ascii_case(v)) {
                issues.push(ConfigIssue::error(
                    field,
                    format!("不认识：{v}（可选 {}，或留空=自动）", allowed.join(" / ")),
                ));
            }
        }
        // 思考强度：空/档位/数字，其他值直接报错（否则请求会被上游 400）
        let protocol = resolved_protocol(&self.llm);
        for (field, raw) in [
            ("llm.reasoning", self.llm.reasoning.as_str()),
            ("llm.reasoning_small", self.llm.reasoning_small.as_str()),
        ] {
            match crate::llm::provider::parse_reasoning(raw) {
                Err(crate::error::AppError::ParamError(msg)) => {
                    issues.push(ConfigIssue::error(field, msg))
                }
                Err(_) => {}
                Ok(Some(r)) => {
                    // 词表按协议收窄：anthropic 不认 xhigh、chat 不认 adaptive
                    if let Some(msg) =
                        crate::llm::provider::check_reasoning(protocol, &self.llm.provider, r)
                    {
                        issues.push(ConfigIssue::error(field, msg));
                    }
                }
                Ok(None) => {}
            }
        }
        // 有官方默认端点的协议（responses / anthropic / gemini）可留空 api_base
        let needs_base = family.map(|p| p.default_base().is_none()).unwrap_or(true);
        if self.llm.api_base.trim().is_empty() {
            if needs_base {
                issues.push(ConfigIssue::error(
                    "llm.api_base",
                    "为空；该协议无默认端点，必须给地址（如 https://api.deepseek.com/v1）；[llm].protocol = \"responses\" / \"anthropic\" / \"gemini\" 可留空",
                ));
            }
        } else if !(self.llm.api_base.starts_with("http://")
            || self.llm.api_base.starts_with("https://"))
        {
            issues.push(ConfigIssue::error(
                "llm.api_base",
                "必须以 http:// 或 https:// 开头",
            ));
        }
        if self.llm.api_key.trim().is_empty() {
            issues.push(ConfigIssue::error(
                "llm.api_key",
                "为空；填模型服务密钥（建议用 `${ENV_VAR}` 引用环境变量），或跑 `minibot onboard`",
            ));
        }
        if self.llm.model.trim().is_empty() {
            issues.push(ConfigIssue::error("llm.model", "为空"));
        }
        if !(0.0..=2.0).contains(&self.llm.temperature) {
            issues.push(ConfigIssue::warn(
                "llm.temperature",
                format!("{} 超出常规范围 0..2", self.llm.temperature),
            ));
        }
        if self.llm.max_tokens == 0 {
            issues.push(ConfigIssue::warn(
                "llm.max_tokens",
                "为 0（将使用服务端默认）",
            ));
        }
        if !self.llm.embed_model.trim().is_empty()
            && self.llm.embed_api_base.trim().is_empty()
            && self.llm.api_base.trim().is_empty()
        {
            issues.push(ConfigIssue::warn(
                "llm.embed_api_base",
                "配置了 embed_model 但既无 embed_api_base 也无 api_base，嵌入将退回本地哈希",
            ));
        }
        if !self.llm.proxy.trim().is_empty()
            && !(self.llm.proxy.starts_with("http://")
                || self.llm.proxy.starts_with("https://")
                || self.llm.proxy.starts_with("socks5://"))
        {
            issues.push(ConfigIssue::error(
                "llm.proxy",
                "必须以 http:// / https:// / socks5:// 开头",
            ));
        }

        // QQ：app_id 与 app_secret 必须成对
        let has_id = !self.qq.app_id.trim().is_empty();
        let has_secret = !self.qq.app_secret.trim().is_empty();
        if has_id && !has_secret {
            issues.push(ConfigIssue::error(
                "qq.app_secret",
                "qq.app_id 已配置但 app_secret 为空",
            ));
        }
        if !has_id && has_secret {
            issues.push(ConfigIssue::error(
                "qq.app_id",
                "qq.app_secret 已配置但 app_id 为空",
            ));
        }
        if !has_id {
            issues.push(ConfigIssue::warn(
                "qq.app_id",
                "为空；启动时会自动进入扫码绑定（手机 QQ 扫终端二维码）",
            ));
        }
        if self.qq.intents == 0 {
            issues.push(ConfigIssue::error("qq.intents", "为 0，收不到任何事件"));
        }
        if self.qq.heartbeat_ms < 1000 {
            issues.push(ConfigIssue::error(
                "qq.heartbeat_ms",
                "小于 1000ms，会被网关判定为异常心跳",
            ));
        }
        match self.qq.msg_format.to_ascii_lowercase().as_str() {
            "" | "plain" | "markdown" => {}
            other => issues.push(ConfigIssue::error(
                "qq.msg_format",
                format!("未知取值 {other}（可选 plain / markdown）"),
            )),
        }
        if !self.qq.allow_from.is_empty() {
            issues.push(ConfigIssue::warn(
                "qq.allow_from",
                format!(
                    "已设置白名单（{} 个 openid），其他用户将被拒绝",
                    self.qq.allow_from.len()
                ),
            ));
        }

        // 记忆
        if self.memory.short_max_msgs < 4 {
            issues.push(ConfigIssue::error(
                "memory.short_max_msgs",
                "小于 4，短期窗口不足以承载一轮对话",
            ));
        }
        if !(self.memory.summarize_at_ratio > 0.0 && self.memory.summarize_at_ratio <= 1.0) {
            issues.push(ConfigIssue::error(
                "memory.summarize_at_ratio",
                "必须在 (0, 1] 区间",
            ));
        }
        if self.memory.persona_forget_days == 0 {
            issues.push(ConfigIssue::error(
                "memory.persona_forget_days",
                "为 0（至少 1）",
            ));
        }
        if self.memory.persona_drop_days <= self.memory.persona_forget_days {
            issues.push(ConfigIssue::error(
                "memory.persona_drop_days",
                format!(
                    "必须大于 persona_forget_days（当前 {} vs {}）",
                    self.memory.persona_drop_days, self.memory.persona_forget_days
                ),
            ));
        }
        if self.memory.forget_half_life_hours <= 0.0 {
            issues.push(ConfigIssue::error(
                "memory.forget_half_life_hours",
                "必须大于 0",
            ));
        }
        if self.memory.long_max_items == 0 {
            issues.push(ConfigIssue::error(
                "memory.long_max_items",
                "为 0，长期记忆无法写入",
            ));
        }
        if self.memory.db_path.trim().is_empty() {
            issues.push(ConfigIssue::error("memory.db_path", "为空"));
        }

        // Agent
        for (path, value) in [
            ("agent.max_react_steps", self.agent.max_react_steps),
            ("agent.max_subagents", self.agent.max_subagents),
            ("agent.max_parallel_nodes", self.agent.max_parallel_nodes),
            (
                "agent.max_read_concurrency",
                self.agent.max_read_concurrency,
            ),
        ] {
            if value == 0 {
                issues.push(ConfigIssue::error(path, "为 0（至少 1）"));
            }
        }
        if self.agent.max_read_concurrency > 32 || self.agent.max_subagents > 32 {
            issues.push(ConfigIssue::warn(
                "agent.max_read_concurrency",
                "并发上限 > 32，可能触发模型服务限流",
            ));
        }
        if self.agent.max_direct_tool_rounds == 0 {
            issues.push(ConfigIssue::error(
                "agent.max_direct_tool_rounds",
                "至少为 1",
            ));
        } else if self.agent.max_direct_tool_rounds > 1000 {
            issues.push(ConfigIssue::warn(
                "agent.max_direct_tool_rounds",
                format!(
                    "{} 过大，单轮耗时可能很长",
                    self.agent.max_direct_tool_rounds
                ),
            ));
        }
        if self.agent.tool_timeout_secs == 0 {
            issues.push(ConfigIssue::error("agent.tool_timeout_secs", "为 0"));
        }
        if self.agent.heartbeat_minutes > 0 && self.agent.heartbeat_file.trim().is_empty() {
            issues.push(ConfigIssue::error(
                "agent.heartbeat_file",
                "heartbeat_minutes>0 但任务清单文件为空",
            ));
        }

        // MCP
        let mut names = std::collections::HashSet::new();
        for (idx, s) in self.mcp.iter().enumerate() {
            let base = format!("mcp[{idx}]");
            if !matches!(s.trust.as_str(), "read-only" | "ask" | "full") {
                issues.push(ConfigIssue::error(
                    format!("{base}.trust"),
                    format!("必须是 read-only / ask / full 之一：{}", s.trust),
                ));
            } else if s.trust == "full" {
                issues.push(ConfigIssue::warn(
                    format!("{base}.trust"),
                    format!(
                        "{} 是零确认模式，全部工具直接执行（只建议本机/自建服务器）",
                        s.name
                    ),
                ));
            }
            for (kind, list) in [
                ("allow_tools", &s.allow_tools),
                ("deny_tools", &s.deny_tools),
            ] {
                for (i, pat) in list.iter().enumerate() {
                    if pat.trim().is_empty() {
                        issues.push(ConfigIssue::warn(
                            format!("{base}.{kind}[{i}]"),
                            "空字符串（已忽略）",
                        ));
                    }
                }
            }
            if s.name.trim().is_empty() {
                issues.push(ConfigIssue::error(format!("{base}.name"), "为空"));
            } else if !names.insert(s.name.clone()) {
                issues.push(ConfigIssue::error(
                    format!("{base}.name"),
                    format!("与前面的服务器重名：{}", s.name),
                ));
            }
            match s.transport.as_str() {
                "stdio" => {
                    if s.command.as_deref().unwrap_or("").trim().is_empty() {
                        issues.push(ConfigIssue::error(
                            format!("{base}.command"),
                            "stdio 传输必须给 command",
                        ));
                    }
                }
                "http" => {
                    let url = s.url.as_deref().unwrap_or("");
                    if !(url.starts_with("http://") || url.starts_with("https://")) {
                        issues.push(ConfigIssue::error(
                            format!("{base}.url"),
                            "http 传输必须给 http(s) URL",
                        ));
                    }
                }
                other => issues.push(ConfigIssue::error(
                    format!("{base}.transport"),
                    format!("未知传输 {other}（可选 stdio / http）"),
                )),
            }
        }

        // 护栏
        for (idx, dir) in self.guard.shell_allow_dirs.iter().enumerate() {
            if !Path::new(dir).is_absolute() {
                issues.push(ConfigIssue::error(
                    format!("guard.shell_allow_dirs[{idx}]"),
                    format!("必须是绝对路径：{dir}"),
                ));
            }
        }
        for (idx, file) in self.guard.shell_allow_files.iter().enumerate() {
            let path = Path::new(file);
            if !path.is_absolute() {
                issues.push(ConfigIssue::error(
                    format!("guard.shell_allow_files[{idx}]"),
                    format!("必须是绝对路径：{file}"),
                ));
            } else if path.is_dir() {
                issues.push(ConfigIssue::error(
                    format!("guard.shell_allow_files[{idx}]"),
                    format!("精确文件授权不能是目录（应写进 shell_allow_dirs）：{file}"),
                ));
            }
        }
        if self.guard.rate_limit_per_min == 0 {
            issues.push(ConfigIssue::error(
                "guard.rate_limit_per_min",
                "为 0（至少 1）",
            ));
        }
        if self.guard.admin_openids.is_empty() {
            issues.push(ConfigIssue::warn(
                "guard.admin_openids",
                "为空：shell/spawn_task 等管理员工具对所有人关闭（扫码绑定时会自动写入扫码人）",
            ));
        }

        issues
    }

    /// 带完整诊断的加载：语法错给行列、`${ENV}` 缺失给字段、非法值给全部问题列表。
    pub fn try_load(path: &Path) -> Result<Self, ConfigLoadError> {
        let mut value: toml::Value = if path.exists() {
            let raw = std::fs::read_to_string(path).map_err(|e| {
                ConfigLoadError::new(ConfigKind::Io, format!("读取 {} 失败：{e}", path.display()))
            })?;
            toml::from_str::<toml::Value>(&raw).map_err(|e| {
                // toml 的 Display 自带行列号与片段
                ConfigLoadError::new(
                    ConfigKind::Parse,
                    format!("解析 {} 失败：{e}", path.display()),
                )
            })?
        } else {
            toml::Value::try_from(Config::default()).map_err(|e| {
                ConfigLoadError::new(ConfigKind::Schema, format!("默认配置序列化失败：{e}"))
            })?
        };

        if !value.is_table() {
            return Err(ConfigLoadError::new(
                ConfigKind::Parse,
                "config.toml 顶层必须是表（[section] 形式）",
            ));
        }

        // `${VAR}` 只在内存解析，不回写
        let mut env_issues = Vec::new();
        expand_env_value(&mut value, "", &mut env_issues);
        if env_issues.iter().any(|i| i.is_error()) {
            return Err(
                ConfigLoadError::new(ConfigKind::Env, "配置引用的环境变量缺失")
                    .with_issues(env_issues),
            );
        }

        let mut cfg: Config = value.try_into().map_err(|e: toml::de::Error| {
            let mut err =
                ConfigLoadError::new(ConfigKind::Schema, format!("配置字段类型/取值不合法：{e}"));
            err.issues
                .push(ConfigIssue::error("(schema)", e.to_string()));
            err
        })?;

        let mut issues = env_issues;
        apply_env_overrides(&mut cfg, &mut issues);
        issues.extend(cfg.check());

        if issues.iter().any(|i| i.is_error()) {
            let errors = issues.iter().filter(|i| i.is_error()).count();
            return Err(ConfigLoadError::new(
                ConfigKind::Schema,
                format!("发现 {errors} 个配置错误"),
            )
            .with_issues(issues));
        }
        Ok(cfg)
    }

    /// 兼容旧调用点：失败时返回可读的多行文本。
    pub fn load(path: &Path) -> Result<Self, String> {
        Self::try_load(path).map_err(|e| e.to_string())
    }

    /// 序列化为 toml::Value（`${ENV}` 不会展开，保持占位符原样）。
    pub fn to_value(&self) -> Result<toml::Value, String> {
        toml::Value::try_from(self).map_err(|e| format!("序列化配置失败：{e}"))
    }

    /// 原子落盘（临时文件 + rename）：崩在中途不会留下半截配置。
    pub fn save(&self, path: &Path) -> Result<(), String> {
        let value = self.to_value()?;
        let text = toml::to_string_pretty(&value).map_err(|e| format!("序列化失败：{e}"))?;
        write_atomic(path, &text)
    }
}

/// 原子写文本（同目录临时文件 + rename）。
pub fn write_atomic(path: &Path, text: &str) -> Result<(), String> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent).map_err(|e| format!("创建目录失败：{e}"))?;
    }
    let tmp = path.with_extension(format!(
        "{}.tmp",
        path.extension().and_then(|e| e.to_str()).unwrap_or("tmp")
    ));
    std::fs::write(&tmp, text).map_err(|e| format!("写临时文件失败：{e}"))?;
    std::fs::rename(&tmp, path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        format!("替换 {} 失败：{e}", path.display())
    })
}

/// 递归补齐默认值（只在缺失时补，不动已有值；对齐 nanobot merge_missing_defaults）。
fn merge_missing(
    existing: &mut toml::Value,
    defaults: &toml::Value,
    prefix: &str,
    added: &mut Vec<String>,
) {
    if let (toml::Value::Table(e), toml::Value::Table(d)) = (existing, defaults) {
        for (key, dv) in d {
            let child = if prefix.is_empty() {
                key.clone()
            } else {
                format!("{prefix}.{key}")
            };
            match e.get_mut(key) {
                Some(ev) => merge_missing(ev, dv, &child, added),
                None => {
                    e.insert(key.clone(), dv.clone());
                    added.push(child);
                }
            }
        }
    }
}

/// `--refresh`：保留现有值、补上新增字段并落盘，返回新增字段路径。
pub fn refresh_file(path: &Path) -> Result<Vec<String>, String> {
    let mut existing: toml::Value = if path.exists() {
        let raw = std::fs::read_to_string(path).map_err(|e| format!("读取失败：{e}"))?;
        toml::from_str(&raw).map_err(|e| format!("解析失败：{e}"))?
    } else {
        toml::Value::Table(toml::map::Map::new())
    };
    if !existing.is_table() {
        return Err("config.toml 顶层必须是表".into());
    }
    let defaults = toml::Value::try_from(Config::default()).map_err(|e| e.to_string())?;
    let mut added = Vec::new();
    merge_missing(&mut existing, &defaults, "", &mut added);
    let text = toml::to_string_pretty(&existing).map_err(|e| e.to_string())?;
    write_atomic(path, &text)?;
    Ok(added)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn tmp(name: &str) -> std::path::PathBuf {
        let dir = crate::testutil::tmp_dir("cfg");
        std::fs::create_dir_all(&dir).unwrap();
        dir.join(name)
    }

    #[test]
    fn env_placeholder_expands_and_reports_missing() {
        let mut issues = Vec::new();
        // SAFETY: 单线程测试内设置/移除进程环境变量
        unsafe { std::env::set_var("MINIBOT_T_KEY", "sk-test-123") };
        let got = expand_env_scalar("Bearer ${MINIBOT_T_KEY}", "llm.api_key", &mut issues);
        assert_eq!(got, "Bearer sk-test-123");
        assert!(issues.is_empty());

        let missing = expand_env_scalar("${MINIBOT_T_NOT_SET}", "llm.api_key", &mut issues);
        assert_eq!(missing, "");
        assert_eq!(issues.len(), 1);
        assert!(issues[0].msg.contains("MINIBOT_T_NOT_SET"));
        unsafe { std::env::remove_var("MINIBOT_T_KEY") };
    }

    #[test]
    fn direct_rounds_default_is_200_and_validated() {
        // 默认值与 nanobot `agents.defaults.max_tool_iterations` 对齐
        assert_eq!(Config::default().agent.max_direct_tool_rounds, 200);
        let mut cfg = Config::default();
        cfg.agent.max_direct_tool_rounds = 0;
        let paths: Vec<String> = cfg.check().iter().map(|i| i.path.clone()).collect();
        assert!(paths.contains(&"agent.max_direct_tool_rounds".to_string()));
        cfg.agent.max_direct_tool_rounds = 5000;
        let warn = cfg
            .check()
            .into_iter()
            .find(|i| i.path == "agent.max_direct_tool_rounds")
            .expect("应给出 warn");
        assert!(!warn.is_error(), "过大只是 warn");
    }

    #[test]
    fn log_defaults_and_validation() {
        let cfg = Config::default();
        assert!(cfg.log.split);
        assert_eq!(cfg.log.keep_days, 14);
        assert_eq!(cfg.log.gz_after_days, 3);
        assert_eq!(cfg.log.dedupe_window_secs, 60);
        assert_eq!(cfg.log.level, "info");
        assert_eq!(cfg.log.error_level, "warn");
        assert_eq!(cfg.log.streams.get("qq").map(String::as_str), Some("debug"));

        let mut bad = Config::default();
        bad.log.level = "verbose".into();
        bad.log.error_level = "info".into();
        bad.log.keep_days = 0;
        bad.log.streams.insert("network".into(), "debug".into());
        bad.log.streams.insert("llm".into(), "loud".into());
        let paths: Vec<String> = bad.check().iter().map(|i| i.path.clone()).collect();
        for want in [
            "log.level",
            "log.error_level",
            "log.keep_days",
            "log.streams.network",
            "log.streams.llm",
        ] {
            assert!(paths.iter().any(|p| p == want), "缺少 {want}：{paths:?}");
        }
        assert!(bad.check().iter().any(|i| i.is_error()));
    }

    #[test]
    fn split_off_warns_about_stream_levels() {
        let mut cfg = Config::default();
        cfg.log.split = false;
        let issues = cfg.check();
        assert!(
            issues
                .iter()
                .any(|i| i.path == "log.streams" && !i.is_error()),
            "split=false 应提示按流级别不生效"
        );
    }

    #[test]
    fn escape_hatches_reject_unknown_values() {
        let mut cfg = Config::default();
        cfg.llm.api_key = "k".into();
        cfg.llm.api_base = "https://x/v1".into();
        // 留空 = 自动，必须不报错（星火以后换型号也不用改配置）
        for v in ["", "max_tokens", "max_completion_tokens"] {
            cfg.llm.token_field = v.into();
            assert!(
                cfg.check()
                    .iter()
                    .all(|i| !(i.is_error() && i.path == "llm.token_field")),
                "token_field={v}"
            );
        }
        cfg.llm.token_field = "tokens".into();
        assert!(
            cfg.check()
                .iter()
                .any(|i| i.is_error() && i.path == "llm.token_field"),
            "写错字段名要挡住"
        );

        cfg.llm.token_field = String::new();
        cfg.llm.thinking = "thinking".into();
        assert!(
            cfg.check()
                .iter()
                .any(|i| i.is_error() && i.path == "llm.thinking")
        );
        cfg.llm.thinking = "effort".into();
        cfg.llm.temperature_policy = "never".into();
        assert!(
            cfg.check()
                .iter()
                .any(|i| i.is_error() && i.path == "llm.temperature_policy")
        );
    }

    #[test]
    fn protocol_fallback_is_validated_and_deduped() {
        let mut cfg = Config::default();
        cfg.llm.api_key = "k".into();
        cfg.llm.api_base = "https://x/v1".into();
        cfg.llm.protocol = "responses".into();
        cfg.llm.protocol_fallback = vec!["chat".into()];
        assert!(
            cfg.check()
                .iter()
                .all(|i| !i.is_error() || !i.path.contains("protocol")),
            "合法组合不该报 protocol 错误"
        );

        cfg.llm.protocol_fallback = vec!["bogus".into()];
        let issues = cfg.check();
        assert!(
            issues
                .iter()
                .any(|i| i.is_error() && i.path == "llm.protocol_fallback[0]"),
            "不认识的备用协议应报错：{issues:?}"
        );

        cfg.llm.protocol_fallback = vec!["responses".into()];
        let issues = cfg.check();
        assert!(
            issues
                .iter()
                .any(|i| !i.is_error() && i.path == "llm.protocol_fallback[0]"),
            "与主协议重复应只提示：{issues:?}"
        );

        cfg.llm.protocol_fallback = vec!["chat".into(), "gemini".into(), "anthropic".into()];
        let issues = cfg.check();
        assert!(
            issues
                .iter()
                .any(|i| !i.is_error() && i.path == "llm.protocol_fallback"),
            "超过 2 个备用协议应提示只取前两个"
        );
    }

    #[test]
    fn check_reports_all_issues_with_paths() {
        let mut cfg = Config::default();
        cfg.llm.api_base.clear();
        cfg.llm.api_key.clear();
        cfg.agent.max_react_steps = 0;
        cfg.memory.summarize_at_ratio = 2.0;
        let issues = cfg.check();
        let paths: Vec<&str> = issues.iter().map(|i| i.path.as_str()).collect();
        assert!(paths.contains(&"llm.api_base"));
        assert!(paths.contains(&"llm.api_key"));
        assert!(paths.contains(&"agent.max_react_steps"));
        assert!(paths.contains(&"memory.summarize_at_ratio"));
        assert!(issues.iter().any(|i| i.is_error()));
    }

    #[test]
    fn try_load_gives_parse_error_with_position() {
        let path = tmp("bad.toml");
        let mut f = std::fs::File::create(&path).unwrap();
        writeln!(f, "[llm\napi_key = 'x'").unwrap();
        drop(f);
        let err = Config::try_load(&path).unwrap_err();
        assert_eq!(err.kind, ConfigKind::Parse);
        assert!(!err.issues.is_empty() || err.summary.contains("解析"));
    }

    #[test]
    fn try_load_expands_env_from_file() {
        unsafe { std::env::set_var("MINIBOT_T_FILE_KEY", "sk-from-env") };
        let path = tmp("env.toml");
        std::fs::write(
            &path,
            "[llm]\napi_base = \"https://api.deepseek.com/v1\"\napi_key = \"${MINIBOT_T_FILE_KEY}\"\n",
        )
        .unwrap();
        let cfg = Config::try_load(&path).unwrap();
        assert_eq!(cfg.llm.api_key, "sk-from-env");
        unsafe { std::env::remove_var("MINIBOT_T_FILE_KEY") };
    }

    /// 示例文件必须覆盖代码里的每一个字段（否则新人照抄 example 会漏配置）。
    /// 允许“故意注释掉走 home 默认值”的四个路径。
    #[test]
    fn example_config_covers_every_default_field() {
        const ALLOW_COMMENTED: &[&str] = &[
            "agent.heartbeat_file",
            "guard.shell_allow_dirs",
            "memory.db_path",
            "qq.media_dir",
        ];

        fn walk(v: &toml::Value, prefix: &str, out: &mut Vec<String>) {
            match v {
                toml::Value::Table(t) => {
                    for (k, child) in t {
                        let p = if prefix.is_empty() {
                            k.clone()
                        } else {
                            format!("{prefix}.{k}")
                        };
                        walk(child, &p, out);
                    }
                }
                toml::Value::Array(a) => {
                    for (i, child) in a.iter().enumerate() {
                        walk(child, &format!("{prefix}[{i}]"), out);
                    }
                }
                _ => out.push(prefix.to_string()),
            }
        }

        let sample: toml::Value = toml::from_str(include_str!("../config.example.toml"))
            .expect("config.example.toml 必须是合法 TOML");
        let mut have = Vec::new();
        walk(&sample, "", &mut have);

        let defaults = Config::default().to_value().expect("默认配置必须可序列化");
        let mut want = Vec::new();
        walk(&defaults, "", &mut want);

        fn base(p: &str) -> &str {
            match p.find('[') {
                Some(i) => &p[..i],
                None => p,
            }
        }
        let missing: Vec<&String> = want
            .iter()
            .filter(|p| !have.contains(p) && !ALLOW_COMMENTED.contains(&base(p)))
            .collect();
        assert!(
            missing.is_empty(),
            "config.example.toml 缺少字段（照抄 example 会漏配）：{missing:?}"
        );

        let extra: Vec<&String> = have
            .iter()
            .filter(|p| !want.contains(p) && !p.starts_with("mcp"))
            .collect();
        assert!(
            extra.is_empty(),
            "config.example.toml 有代码里不存在的字段（拼写错误？）：{extra:?}"
        );
    }

    #[test]
    fn refresh_adds_missing_defaults_and_keeps_values() {
        let path = tmp("refresh.toml");
        std::fs::write(&path, "[llm]\napi_key = \"sk-keep\"\n").unwrap();
        let added = refresh_file(&path).unwrap();
        assert!(added.iter().any(|p| p.starts_with("llm.")));
        let reloaded = Config::try_load(&path);
        // 说明：refresh 后缺 LLM base 仍会报错，但原值必须被保留
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("sk-keep"));
        assert!(added.iter().any(|p| p == "llm.api_base"));
        let _ = reloaded;
    }

    #[test]
    fn save_roundtrips_and_is_parseable() {
        let path = tmp("save.toml");
        let mut cfg = Config::default();
        cfg.llm.api_base = "https://api.deepseek.com/v1".into();
        cfg.llm.api_key = "sk-round".into();
        cfg.save(&path).unwrap();
        let back = Config::try_load(&path).unwrap();
        assert_eq!(back.llm.api_key, "sk-round");
        assert_eq!(back.agent.max_subagents, cfg.agent.max_subagents);
    }
}
