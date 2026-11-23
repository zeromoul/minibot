//! 配置热重载：
//!
//! 设计取舍（对齐 nanobot 的 watcher + 「按节声明是否需重启」）——
//! 配置分两区，热区改完立即生效，冷区改完只提示重启，避免「改个限速要重启 bot」。
//!
//! - 热区（本模块 swap 后立即生效）：网关/策略/记忆/并发/心跳等纯读取字段，
//!   全部走 [`HotCfg::get`] 在事件处理与维护循环里现取。
//! - 冷区（需重启）：QQ 凭据与 intents、LLM 客户端参数、MCP 服务器表、
//!   `memory.db_path`、`guard.shell_allow_dirs`——这些在装配期被固化进
//!   TokenManager / LlmClient / Embedder / Registry / Db，热换会造成半新半旧。
//!
//! 失效策略（fail-open to old）：新文件解析或校验失败时**保留旧配置继续跑**，
//! 只把诊断打日志，绝不让一次手滑的编辑把线上 bot 打死。

use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use tracing::{info, warn};

use crate::config::{Config, ConfigIssue, ConfigKind, ConfigLoadError};

/// 轮询间隔：文件 mtime+长度没变就什么都不做（比 inotify 简单，跨平台一致）。
const POLL_INTERVAL: Duration = Duration::from_secs(2);

/// 冷区字段（改了必须重启）。用点路径表达，与 `toml::Value` 叶路径同构。
pub const COLD_FIELDS: &[&str] = &[
    "qq.app_id",
    "qq.app_secret",
    "qq.sandbox",
    "qq.intents",
    "qq.heartbeat_ms",
    "llm.api_base",
    "llm.api_key",
    "llm.model",
    "llm.small_model",
    "llm.embed_model",
    "llm.embed_api_base",
    "llm.embed_api_key",
    "llm.proxy",
    "llm.max_tokens",
    "llm.temperature",
    "agent.max_subagents",
    "agent.max_read_concurrency",
    "memory.db_path",
    "guard.shell_allow_dirs",
    "guard.sensitive_tools",
];

/// 配置热存：`RwLock<Arc<Config>>`，读路径只 clone Arc（不做深拷贝）。
pub struct HotCfg {
    inner: RwLock<Arc<Config>>,
    path: PathBuf,
}

/// 一次重载的结果。
#[derive(Debug, Clone)]
pub enum Reload {
    /// 文件没变（mtime/大小相同）
    Unchanged,
    /// 已生效
    Applied {
        /// 立即生效的字段
        hot: Vec<String>,
        /// 需要重启才生效的字段
        restart: Vec<String>,
    },
    /// 新配置不可用：旧配置继续跑
    Invalid {
        kind: ConfigKind,
        summary: String,
        issues: Vec<ConfigIssue>,
    },
}

impl HotCfg {
    pub fn new(cfg: Config, path: PathBuf) -> Arc<Self> {
        Arc::new(Self {
            inner: RwLock::new(Arc::new(cfg)),
            path,
        })
    }

    /// 取当前配置快照（Arc clone，无深拷贝开销）。
    pub fn get(&self) -> Arc<Config> {
        match self.inner.read() {
            Ok(g) => g.clone(),
            // 写锁中毒（持锁线程 panic）：recover 出内部值，继续服务
            Err(poisoned) => poisoned.into_inner().clone(),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// 直接替换（onboard 保存后立即生效，不必等 watcher 轮询）。
    /// 返回需要重启才生效的字段列表。
    pub fn swap(&self, cfg: Config) -> Vec<String> {
        let old = self.get();
        let restart = restart_required(&old, &cfg);
        match self.inner.write() {
            Ok(mut g) => *g = Arc::new(cfg),
            Err(poisoned) => *poisoned.into_inner() = Arc::new(cfg),
        }
        restart
    }

    /// 从磁盘重载一次（watcher 与 `minibot config reload` 共用）。
    pub fn reload(&self) -> Reload {
        match Config::try_load(&self.path) {
            Ok(cfg) => {
                let old = self.get();
                let changed = changed_fields(&old, &cfg);
                if changed.is_empty() {
                    return Reload::Unchanged;
                }
                let restart = restart_required(&old, &cfg);
                let hot: Vec<String> = changed
                    .iter()
                    .filter(|p| !is_cold(p) && !restart.contains(p))
                    .cloned()
                    .collect();
                match self.inner.write() {
                    Ok(mut g) => *g = Arc::new(cfg),
                    Err(poisoned) => *poisoned.into_inner() = Arc::new(cfg),
                }
                Reload::Applied { hot, restart }
            }
            Err(e) => Reload::Invalid {
                kind: e.kind,
                summary: e.summary,
                issues: e.issues,
            },
        }
    }
}

/// 字段是否属于冷区（含其下所有子路径，如 mcp / mcp[0].url）。
pub fn is_cold(path: &str) -> bool {
    COLD_FIELDS
        .iter()
        .any(|c| path == *c || path.starts_with(&format!("{c}.")))
        || path == "mcp"
        || path.starts_with("mcp[")
}

/// 两个配置之间变化了的全部叶路径。
pub fn changed_fields(a: &Config, b: &Config) -> Vec<String> {
    let (va, vb) = match (a.to_value(), b.to_value()) {
        (Ok(x), Ok(y)) => (x, y),
        _ => return Vec::new(),
    };
    let mut left = Vec::new();
    let mut right = Vec::new();
    leaf_paths(&va, "", &mut left);
    leaf_paths(&vb, "", &mut right);
    let map_a = collect(&va);
    let map_b = collect(&vb);
    let mut out: Vec<String> = Vec::new();
    for p in left.iter().chain(right.iter()) {
        if map_a.get(p) != map_b.get(p) && !out.contains(p) {
            out.push(p.clone());
        }
    }
    out.sort();
    out
}

/// 需要重启的字段（冷区里变化了的）。
pub fn restart_required(a: &Config, b: &Config) -> Vec<String> {
    changed_fields(a, b)
        .into_iter()
        .filter(|p| is_cold(p))
        .collect()
}

fn collect(v: &toml::Value) -> std::collections::HashMap<String, String> {
    let mut paths = Vec::new();
    leaf_paths(v, "", &mut paths);
    let mut out = std::collections::HashMap::new();
    for p in paths {
        let leaf = get_path(v, &p);
        out.insert(p, leaf.map(|x| x.to_string()).unwrap_or_default());
    }
    out
}

fn get_path<'a>(v: &'a toml::Value, path: &str) -> Option<&'a toml::Value> {
    let mut cur = v;
    for seg in path.split('.') {
        // 数组段：`mcp[0]` → key + index
        let (key, idx) = match seg.find('[') {
            Some(pos) => {
                let key = &seg[..pos];
                let idx: usize = seg[pos + 1..seg.len() - 1].parse().ok()?;
                (key, Some(idx))
            }
            None => (seg, None),
        };
        if !key.is_empty() {
            cur = cur.get(key)?;
        }
        if let Some(i) = idx {
            cur = cur.get(i)?;
        }
    }
    Some(cur)
}

fn leaf_paths(v: &toml::Value, prefix: &str, out: &mut Vec<String>) {
    match v {
        toml::Value::Table(t) => {
            for (k, child) in t {
                let p = if prefix.is_empty() {
                    k.clone()
                } else {
                    format!("{prefix}.{k}")
                };
                leaf_paths(child, &p, out);
            }
        }
        toml::Value::Array(items) => {
            for (i, child) in items.iter().enumerate() {
                let p = format!("{prefix}[{i}]");
                leaf_paths(child, &p, out);
            }
            if items.is_empty() {
                out.push(prefix.to_string());
            }
        }
        _ => out.push(prefix.to_string()),
    }
}

/// 后台轮询 watcher：文件 mtime/大小变化 → `reload()`。
pub fn spawn_watcher(hot: Arc<HotCfg>) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut last = stamp(hot.path());
        // 首次探针即失败（文件不存在）也继续等，用户可能稍后创建
        loop {
            tokio::time::sleep(POLL_INTERVAL).await;
            let now = stamp(hot.path());
            if now == last {
                continue;
            }
            last = now;
            match hot.reload() {
                Reload::Unchanged => {}
                Reload::Applied {
                    hot: changed,
                    restart,
                } => {
                    // 日志级别/折叠窗口跟着热改（换 subscriber 做不到，改的是运行时值）
                    crate::logging::refresh(&hot.get());
                    info!(
                        "配置已热重载：立即生效 [{}]",
                        if changed.is_empty() {
                            "无".to_string()
                        } else {
                            changed.join(", ")
                        }
                    );
                    if !restart.is_empty() {
                        warn!(
                            "以下字段需重启才生效（`minibot restart`）：{}",
                            restart.join(", ")
                        );
                    }
                }
                Reload::Invalid {
                    kind,
                    summary,
                    issues,
                } => {
                    warn!("配置热重载失败（{}），继续使用旧配置：{summary}", kind);
                    for i in &issues {
                        warn!("  - {i}");
                    }
                }
            }
        }
    })
}

/// 探针：修改时间 + 文件长度（内容变但 mtime 被保留的极端场景交给 `config reload` 手动触发）。
fn stamp(path: &Path) -> (Option<std::time::SystemTime>, u64) {
    match std::fs::metadata(path) {
        Ok(m) => (m.modified().ok(), m.len()),
        Err(_) => (None, 0),
    }
}

/// 把 `ConfigLoadError` 渲染成给终端/日志看的多行文本。
pub fn render_error(e: &ConfigLoadError) -> String {
    let mut s = format!("{}（kind={}）", e.summary, e.kind);
    for i in &e.issues {
        s.push_str(&format!("\n  - {i}"));
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base() -> Config {
        let mut c = Config::default();
        c.llm.api_base = "https://api.deepseek.com/v1".into();
        c.llm.api_key = "sk-test".into();
        c
    }

    fn tmp_file(name: &str, text: &str) -> PathBuf {
        let dir = crate::testutil::tmp_dir("hotcfg");
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join(name);
        std::fs::write(&p, text).unwrap();
        p
    }

    #[test]
    fn changed_fields_separates_hot_and_cold() {
        let a = base();
        let mut b = a.clone();
        b.memory.short_max_msgs = a.memory.short_max_msgs + 3;
        b.guard.rate_limit_per_min = a.guard.rate_limit_per_min + 5;

        let changed = changed_fields(&a, &b);
        assert!(changed.contains(&"memory.short_max_msgs".to_string()));
        assert!(changed.contains(&"guard.rate_limit_per_min".to_string()));

        let restart = restart_required(&a, &b);
        assert!(restart.is_empty(), "热区字段不该要求重启：{restart:?}");
    }

    #[test]
    fn cold_field_is_flagged_for_restart() {
        let a = base();
        let mut b = a.clone();
        b.llm.model = "other-model".into();
        b.agent.max_subagents = a.agent.max_subagents + 1;
        let restart = restart_required(&a, &b);
        assert!(restart.contains(&"llm.model".to_string()));
        assert!(restart.contains(&"agent.max_subagents".to_string()));
    }

    #[test]
    fn mcp_table_counts_as_cold() {
        let a = base();
        let mut b = a.clone();
        b.memory.idle_compress_minutes = a.memory.idle_compress_minutes + 1;
        assert!(is_cold("mcp"));
        assert!(is_cold("mcp[0].url"));
        assert!(!is_cold("memory.short_max_msgs"));
        // 改热区字段，mcp 未变 → 不该被要求重启
        assert!(restart_required(&a, &b).is_empty());
    }

    #[test]
    fn reload_applies_hot_change() {
        let path = tmp_file(
            "hot.toml",
            "[llm]\napi_base = \"https://api.deepseek.com/v1\"\napi_key = \"sk-test\"\n[memory]\nshort_max_msgs = 12\n",
        );
        let hot = HotCfg::new(base(), path.clone());
        // 初始快照来自 base()（与文件内容无关），reload 才读盘
        assert_eq!(
            hot.get().memory.short_max_msgs,
            Config::default().memory.short_max_msgs
        );

        std::fs::write(
            &path,
            "[llm]\napi_base = \"https://api.deepseek.com/v1\"\napi_key = \"sk-test\"\n[memory]\nshort_max_msgs = 18\n",
        )
        .unwrap();
        match hot.reload() {
            Reload::Applied {
                hot: changed,
                restart,
            } => {
                assert!(changed.contains(&"memory.short_max_msgs".to_string()));
                assert!(restart.is_empty(), "不该要求重启：{restart:?}");
            }
            other => panic!("期望 Applied，实际 {other:?}"),
        }
        assert_eq!(hot.get().memory.short_max_msgs, 18);
    }

    #[test]
    fn invalid_reload_keeps_old_config() {
        let path = tmp_file(
            "bad.toml",
            "[llm]\napi_base = \"https://api.deepseek.com/v1\"\napi_key = \"sk-old\"\n",
        );
        let hot = HotCfg::new(base(), path.clone());
        std::fs::write(&path, "[llm\napi_key = 'broken'").unwrap();
        match hot.reload() {
            Reload::Invalid { kind, .. } => assert_eq!(kind, ConfigKind::Parse),
            other => panic!("期望 Invalid，实际 {other:?}"),
        }
        // fail-open：旧配置仍在服务（HotCfg::new 注入的 base() 快照）
        assert_eq!(hot.get().llm.api_key, "sk-test");
    }

    #[test]
    fn swap_reports_restart_and_takes_effect() {
        let path = tmp_file("swap.toml", "x = 1");
        let hot = HotCfg::new(base(), path.clone());
        let mut next = base();
        next.qq.intents = 1 << 25;
        next.memory.short_max_msgs = 9;
        let restart = hot.swap(next);
        assert_eq!(restart, vec!["qq.intents".to_string()]);
        assert_eq!(hot.get().memory.short_max_msgs, 9);
    }
}
