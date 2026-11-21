//! minibot 配置：config.toml + 环境变量覆盖（MINIBOT_ 前缀）。
//! 占位符取值见 README 占位符表；缺省值允许空跑（无 QQ 凭证时仅内部测试模式）。

use serde::Deserialize;
use std::path::Path;

pub const INTENT_GROUP_AND_C2C: u32 = 1 << 25; // GROUP_AT_MESSAGE_CREATE / GROUP_MESSAGE_CREATE(需白名单) / C2C_MESSAGE_CREATE ...
pub const INTENT_INTERACTION: u32 = 1 << 26; // INTERACTION_CREATE（按钮/快捷菜单/反馈/授权等互动事件）
pub const INTENT_DIRECT_MESSAGE: u32 = 1 << 12;
pub const INTENT_PUBLIC_GUILD_MESSAGES: u32 = 1 << 30;

#[derive(Debug, Clone, Deserialize, Default)]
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
}

#[derive(Debug, Clone, Deserialize)]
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
    "sandbox/attachments".into()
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

#[derive(Debug, Clone, Deserialize)]
pub struct LlmCfg {
    /// OpenAI 兼容接口，如 https://api.deepseek.com/v1  [TARGET=LLM_API_BASE]
    #[serde(default)]
    pub api_base: String,
    #[serde(default)]
    pub api_key: String,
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
    #[serde(default)]
    pub max_tokens: u32,
    #[serde(default = "d_temp")]
    pub temperature: f32,
}
impl Default for LlmCfg {
    fn default() -> Self {
        Self {
            api_base: String::new(),
            api_key: String::new(),
            model: d_model(),
            small_model: d_small_model(),
            embed_model: String::new(),
            embed_api_base: String::new(),
            embed_api_key: String::new(),
            proxy: String::new(),
            max_tokens: 4096,
            temperature: d_temp(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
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
            forget_half_life_hours: d_half_life(),
            db_path: d_dbpath(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct AgentCfg {
    /// ReAct 最大轮数
    #[serde(default = "d_max_steps")]
    pub max_react_steps: usize,
    /// 单工具执行超时（秒）
    #[serde(default = "d_tool_timeout")]
    pub tool_timeout_secs: u64,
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
}
impl Default for AgentCfg {
    fn default() -> Self {
        Self {
            max_react_steps: d_max_steps(),
            tool_timeout_secs: d_tool_timeout(),
            max_subagents: d_max_sub(),
            max_parallel_nodes: d_max_parallel(),
            max_read_concurrency: d_max_read(),
            kill_grace_secs: d_kill_grace(),
            evolve_every_tasks: d_evolve_every(),
            heartbeat_minutes: d_hb_minutes(),
            heartbeat_file: d_hb_file(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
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
}

#[derive(Debug, Clone, Deserialize)]
pub struct GuardCfg {
    /// 允许 shell 工具执行的目录（受限白名单；绝对路径）
    #[serde(default)]
    pub shell_allow_dirs: Vec<String>,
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
            shell_allow_dirs: Vec::new(),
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
fn d_temp() -> f32 {
    0.6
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
    "minibot.db".into()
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
    "HEARTBEAT.md".into()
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

impl Config {
    /// 读取 config.toml，随后环境变量覆盖（MINIBOT_QQ_APPID / MINIBOT_QQ_APPSECRET /
    /// MINIBOT_LLM_API_BASE / MINIBOT_LLM_API_KEY / MINIBOT_LLM_MODEL）。
    pub fn load(path: &Path) -> Result<Self, String> {
        let mut cfg: Config = if path.exists() {
            let raw = std::fs::read_to_string(path).map_err(|e| format!("读配置失败: {e}"))?;
            toml::from_str(&raw).map_err(|e| format!("解析 config.toml 失败: {e}"))?
        } else {
            Config::default()
        };
        if let Ok(v) = std::env::var("MINIBOT_QQ_APPID") {
            cfg.qq.app_id = v;
        }
        if let Ok(v) = std::env::var("MINIBOT_QQ_APPSECRET") {
            cfg.qq.app_secret = v;
        }
        if let Ok(v) = std::env::var("MINIBOT_LLM_API_BASE") {
            cfg.llm.api_base = v;
        }
        if let Ok(v) = std::env::var("MINIBOT_LLM_API_KEY") {
            cfg.llm.api_key = v;
        }
        if let Ok(v) = std::env::var("MINIBOT_LLM_MODEL") {
            cfg.llm.model = v;
        }
        if !cfg.qq.app_id.is_empty() && cfg.qq.app_secret.is_empty() {
            return Err("qq.app_id 已配置但 app_secret 为空".into());
        }
        Ok(cfg)
    }
}
