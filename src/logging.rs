//! 日志系统：按模块分流成多个按天滚动文件 + 跨模块 error.log，支持级别热重载、
//! 同一目标同类告警的窗口折叠、旧文件 gzip 归档。
//!
//! 分流点在 tracing 的**层（Layer）**，业务代码不用改一行：
//! - `main`  → `minibot.log.YYYY-MM-DD`（未归类到下列任何一族的目标 + 第三方 crate）
//! - `qq`    → `qq.log.*`（token / api / gateway / bind）
//! - `llm`   → `llm.log.*`
//! - `agent` → `agent.log.*`（runtime / agent / tools / planner / memory）
//! - `cron`  → `cron.log.*`（cron / heartbeat）
//! - `error` → `error.log.*`（跨模块 WARN/ERROR，唯一双写流）
//!
//! 其余约定：
//! - 级别：`RUST_LOG` 写成裸级别时优先；否则 `[log] level` 作全局地板，
//!   每个流的级别取 `[log.streams.<流>]`。**改这些不用重启**（`LogRuntime` 里是 RwLock）。
//! - 折叠：`[log] dedupe_window_secs`（默认 60，0=关闭）内同一 `target + 级别` 的
//!   WARN/ERROR 只写第一条，其余计数，窗口结束时由 `minibot::dedup` 汇总一条。
//! - 轮转：UTC 按天（`Rotation::DAILY`），每流最多保留 `[log] keep_days` 个文件；
//!   `[log] gz_after_days` 天后自动压成 `.gz`。
//! - 后台模式（`minibot start`）：stdout/stderr 已被父进程落 `minibot.out.log`，
//!   故只装文件层，避免同一份日志写两遍。
//! - `[log] split = false` → 回到单文件 `minibot.log`（逃生门；改它需重启）。
//! - 返回的 `WorkerGuard` 列表必须保活到进程退出，否则文件缓冲会丢尾部日志。
//!
//! 注意：`tracing_subscriber` 的 `fmt::Layer<S, ..>` 把被挂载的 Subscriber 类型写进了泛型，
//! 因此各层统一 `.boxed()` 成 `Box<dyn Layer<Registry>>` 后装进 `Vec` 再挂载
//! （`impl<S, L> Layer<S> for Vec<L>`），不要拆成返回 `Layer` 的辅助函数——那会把 S 钉死成
//! `Registry` 而无法叠加到 `Layered<EnvFilter, Registry>` 上。折叠过滤器必须**包在整组文件层外面**
//! 只判一次，若放进每个层的闭包里，第一个层命中就会把后续层判成「重复」而丢掉整条日志。
use std::collections::{BTreeMap, HashMap};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::{Duration, Instant};

use flate2::Compression;
use flate2::write::GzEncoder;
use tracing::level_filters::LevelFilter;
use tracing_appender::non_blocking::{NonBlocking, WorkerGuard};
use tracing_subscriber::filter::filter_fn;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::layer::{Context, Filter};
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::{Layer, Registry, fmt};

/// 汇总日志（折叠统计）使用的 target；自身不受折叠约束。
pub const DEDUP_TARGET: &str = "minibot::dedup";

/// 日志流：一族模块一个文件。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stream {
    Main,
    Qq,
    Llm,
    Agent,
    Cron,
    Error,
}

impl Stream {
    /// 除 `error` 外的全部分流（`error` 是双写汇总视图，单独装配）。
    pub const SPLIT: [Stream; 5] = [
        Stream::Main,
        Stream::Qq,
        Stream::Llm,
        Stream::Agent,
        Stream::Cron,
    ];
    pub const ALL: [Stream; 6] = [
        Stream::Main,
        Stream::Qq,
        Stream::Llm,
        Stream::Agent,
        Stream::Cron,
        Stream::Error,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Stream::Main => "main",
            Stream::Qq => "qq",
            Stream::Llm => "llm",
            Stream::Agent => "agent",
            Stream::Cron => "cron",
            Stream::Error => "error",
        }
    }

    /// 文件前缀：`<prefix>.YYYY-MM-DD`（`main` 沿用历史的 `minibot.log`）。
    pub fn prefix(self) -> &'static str {
        match self {
            Stream::Main => "minibot.log",
            Stream::Qq => "qq.log",
            Stream::Llm => "llm.log",
            Stream::Agent => "agent.log",
            Stream::Cron => "cron.log",
            Stream::Error => "error.log",
        }
    }

    /// 全部分流名（供 CLI 帮助与 `--stream all` 展开）。
    pub fn all_names() -> Vec<&'static str> {
        Stream::ALL.iter().map(|s| s.name()).collect()
    }

    /// 解析 CLI/配置里的流名；`all` 与 `minibot` 作为别名。
    pub fn from_name(s: &str) -> Option<Stream> {
        match s.trim().to_ascii_lowercase().as_str() {
            "main" | "minibot" => Some(Stream::Main),
            "qq" => Some(Stream::Qq),
            "llm" => Some(Stream::Llm),
            "agent" => Some(Stream::Agent),
            "cron" => Some(Stream::Cron),
            "error" | "err" => Some(Stream::Error),
            _ => None,
        }
    }
}

/// 目标模块 → 日志流（纯函数，单测覆盖）。
///
/// 归类规则只看 `minibot::` 下的子树前缀；第三方 target 与未归类模块都进 `main`。
pub fn stream_for_target(target: &str) -> Stream {
    let t = target.trim();
    if t.starts_with("minibot::qq") {
        Stream::Qq
    } else if t.starts_with("minibot::llm") {
        Stream::Llm
    } else if t.starts_with("minibot::runtime")
        || t.starts_with("minibot::agent")
        || t.starts_with("minibot::tools")
        || t.starts_with("minibot::planner")
        || t.starts_with("minibot::memory")
    {
        Stream::Agent
    } else if t.starts_with("minibot::cron") || t.starts_with("minibot::heartbeat") {
        Stream::Cron
    } else {
        Stream::Main
    }
}

/// 级别字符串 → `LevelFilter`（非法值回落 `fallback`，`check()` 已提前拦过）。
pub fn parse_level(s: &str, fallback: LevelFilter) -> LevelFilter {
    match s.trim().to_ascii_lowercase().as_str() {
        "off" => LevelFilter::OFF,
        "error" => LevelFilter::ERROR,
        "warn" | "warning" => LevelFilter::WARN,
        "info" => LevelFilter::INFO,
        "debug" => LevelFilter::DEBUG,
        "trace" => LevelFilter::TRACE,
        _ => fallback,
    }
}

/// `Level` → 稳定序号（折叠键用；`tracing::Level` 不支持 `as u8`）。
fn level_code(l: tracing::Level) -> u8 {
    match l {
        x if x == tracing::Level::ERROR => 0,
        x if x == tracing::Level::WARN => 1,
        x if x == tracing::Level::INFO => 2,
        x if x == tracing::Level::DEBUG => 3,
        _ => 4,
    }
}

/// 序号 → 名字（汇总文案用）。
fn level_name(code: u8) -> &'static str {
    match code {
        0 => "ERROR",
        1 => "WARN",
        2 => "INFO",
        3 => "DEBUG",
        _ => "TRACE",
    }
}

/// 级别字符串是否合法（供 `Config::check()` 复用，避免两处写法漂移）。
pub fn is_valid_level(s: &str) -> bool {
    matches!(
        s.trim().to_ascii_lowercase().as_str(),
        "off" | "error" | "warn" | "warning" | "info" | "debug" | "trace"
    )
}

/// 运行时日志级别（可热改）。
#[derive(Debug, Clone)]
struct Levels {
    floor: LevelFilter,
    error: LevelFilter,
    per_stream: HashMap<&'static str, LevelFilter>,
}

/// 日志运行时：级别用 `RwLock` 存，热重载时直接换掉，不需要重装 subscriber。
#[derive(Debug)]
pub struct LogRuntime {
    levels: RwLock<Levels>,
    dedupe: Arc<DedupState>,
}

static RUNTIME: OnceLock<Arc<LogRuntime>> = OnceLock::new();

impl LogRuntime {
    pub fn new(cfg: &crate::config::Config) -> Arc<Self> {
        Arc::new(Self {
            levels: RwLock::new(Levels::from_config(cfg)),
            dedupe: Arc::new(DedupState::new(cfg.log.dedupe_window_secs)),
        })
    }

    pub fn level_for(&self, stream: Stream) -> LevelFilter {
        let lv = self.levels.read().unwrap_or_else(|e| e.into_inner());
        match stream {
            Stream::Error => lv.error,
            s => *lv.per_stream.get(s.name()).unwrap_or(&lv.floor),
        }
    }

    pub fn floor(&self) -> LevelFilter {
        self.levels.read().unwrap_or_else(|e| e.into_inner()).floor
    }

    /// 按新配置刷新级别（热重载调用；`split` 的变化不影响已装好的层）。
    pub fn apply(&self, cfg: &crate::config::Config) {
        let next = Levels::from_config(cfg);
        *self.levels.write().unwrap_or_else(|e| e.into_inner()) = next;
        self.dedupe.set_window_ms(cfg.log.dedupe_window_secs);
    }

    pub fn dedupe(&self) -> Arc<DedupState> {
        self.dedupe.clone()
    }
}

impl Levels {
    fn from_config(cfg: &crate::config::Config) -> Self {
        let floor = std::env::var("RUST_LOG")
            .ok()
            .and_then(|v| {
                let t = v.trim().to_ascii_lowercase();
                if t.contains(',') || t.contains('=') || !is_valid_level(&t) {
                    None
                } else {
                    Some(parse_level(&t, LevelFilter::INFO))
                }
            })
            .unwrap_or_else(|| parse_level(&cfg.log.level, LevelFilter::INFO));
        let error = parse_level(&cfg.log.error_level, LevelFilter::WARN);
        let mut per_stream = HashMap::new();
        for (k, v) in &cfg.log.streams {
            if let Some(stream) = Stream::from_name(k) {
                per_stream.insert(stream.name(), parse_level(v, floor));
            }
        }
        Self {
            floor,
            error,
            per_stream,
        }
    }
}

/// 当前运行中的日志运行时（`init` 之后才可用；`None` 表示日志还没装起来）。
pub fn runtime() -> Option<Arc<LogRuntime>> {
    RUNTIME.get().cloned()
}

/// 热重载入口：`HotCfg` 换配置后调用，立即生效（非法值由 `check()` 提前拦过）。
pub fn refresh(cfg: &crate::config::Config) {
    if let Some(rt) = runtime() {
        rt.apply(cfg);
    }
}

/// 折叠状态：窗口内同一 `(target, 级别)` 只放行第一条，其余计数。
#[derive(Debug)]
pub struct DedupState {
    window_ms: std::sync::atomic::AtomicU64,
    last: Mutex<HashMap<(String, u8), Instant>>,
    suppressed: Mutex<BTreeMap<(String, u8), u64>>,
}

impl DedupState {
    pub fn new(window_secs: u64) -> Self {
        Self {
            window_ms: std::sync::atomic::AtomicU64::new(window_secs.saturating_mul(1000)),
            last: Mutex::new(HashMap::new()),
            suppressed: Mutex::new(BTreeMap::new()),
        }
    }

    pub fn set_window_ms(&self, secs: u64) {
        self.window_ms.store(
            secs.saturating_mul(1000),
            std::sync::atomic::Ordering::Relaxed,
        );
    }

    pub fn window_ms(&self) -> u64 {
        self.window_ms.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// 是否放行这条事件（只折叠 WARN/ERROR，且汇总日志自身永不折叠）。
    pub fn allow(&self, target: &str, level: tracing::Level) -> bool {
        let window = self.window_ms();
        if window == 0 || level > tracing::Level::WARN || target == DEDUP_TARGET {
            return true;
        }
        let key = (target.to_string(), level_code(level));
        let mut last = self.last.lock().unwrap_or_else(|e| e.into_inner());
        match last.get(&key) {
            Some(at) if at.elapsed() < Duration::from_millis(window) => {
                drop(last);
                let mut sup = self.suppressed.lock().unwrap_or_else(|e| e.into_inner());
                *sup.entry(key).or_insert(0) += 1;
                false
            }
            _ => {
                last.insert(key, Instant::now());
                true
            }
        }
    }

    /// 取走并清空累计的折叠计数（目标, 级别码, 次数）。
    pub fn drain(&self) -> Vec<(String, u8, u64)> {
        let mut sup = self.suppressed.lock().unwrap_or_else(|e| e.into_inner());
        let out: Vec<(String, u8, u64)> =
            sup.iter().map(|((t, l), n)| (t.clone(), *l, *n)).collect();
        sup.clear();
        out
    }
}

/// 包在整组文件层外面的折叠过滤器。
struct DedupFilter(Arc<DedupState>);

impl<S: tracing::Subscriber> Filter<S> for DedupFilter {
    fn enabled(&self, meta: &tracing::Metadata<'_>, _cx: &Context<'_, S>) -> bool {
        self.0.allow(meta.target(), *meta.level())
    }
}

/// 按天目录写入器：`logs/<YYYY>/<MM>/<DD>/<prefix>`，跨零点自动换目录。
///
/// `tracing_appender::rolling` 只能做到「同目录多文件」，做不到「一天一个目录」，
/// 所以这里自己管文件句柄：每次写前比一次 UTC 日期，变了就重开文件（`append` 模式）。
pub struct DateDirWriter {
    root: PathBuf,
    prefix: &'static str,
    date: String,
    file: Option<std::fs::File>,
}

impl DateDirWriter {
    pub fn new(stream: Stream) -> Self {
        Self::at(crate::service::log_dir(), stream)
    }

    /// 指定根目录（测试用；生产走 `log_dir()`）。
    pub fn at(root: PathBuf, stream: Stream) -> Self {
        Self {
            root,
            prefix: stream.prefix(),
            date: String::new(),
            file: None,
        }
    }

    fn ensure(&mut self) -> std::io::Result<()> {
        let now = chrono::Utc::now();
        let today = now.format("%Y-%m-%d").to_string();
        if self.date == today && self.file.is_some() {
            return Ok(());
        }
        // 年/月/日 三级目录：`logs/2026/11/23/qq.log`
        let dir = self
            .root
            .join(now.format("%Y").to_string())
            .join(now.format("%m").to_string())
            .join(now.format("%d").to_string());
        std::fs::create_dir_all(&dir)?;
        let file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(dir.join(self.prefix))?;
        self.date = today;
        self.file = Some(file);
        Ok(())
    }
}

impl Write for DateDirWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.ensure()?;
        match self.file.as_mut() {
            Some(f) => f.write_all(buf).map(|_| buf.len()),
            None => Ok(buf.len()),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match self.file.as_mut() {
            Some(f) => f.flush(),
            None => Ok(()),
        }
    }
}

fn build(stream: Stream) -> Option<(NonBlocking, WorkerGuard)> {
    Some(tracing_appender::non_blocking(DateDirWriter::new(stream)))
}

/// 初始化全局 subscriber。返回的 guard 必须存活到进程退出。
pub fn init(cfg: &crate::config::Config) -> Vec<WorkerGuard> {
    let rt = LogRuntime::new(cfg);
    let dedupe = rt.dedupe();
    let _ = RUNTIME.set(rt.clone());

    let mut file_layers: Vec<Box<dyn Layer<Registry> + Send + Sync>> = Vec::new();
    let mut guards: Vec<WorkerGuard> = Vec::new();

    // route=false：不做 target 归类（兼容模式的一次性全量文件）
    let push_layer = |stream: Stream,
                      route: bool,
                      rt: Arc<LogRuntime>,
                      layers: &mut Vec<Box<dyn Layer<Registry> + Send + Sync>>,
                      guards: &mut Vec<WorkerGuard>| {
        let Some((writer, guard)) = build(stream) else {
            return;
        };
        guards.push(guard);
        layers.push(
            fmt::layer()
                .with_writer(writer)
                .with_ansi(false)
                .with_target(true)
                .with_line_number(true)
                .with_filter(filter_fn(move |meta| {
                    let lv = *meta.level();
                    let floor = rt.floor();
                    if floor == LevelFilter::OFF {
                        return false;
                    }
                    // 流级别每次现读，改 [log]/[log.streams] 无需重启
                    let level = rt.level_for(stream);
                    if level == LevelFilter::OFF || level < lv || floor < lv {
                        return false;
                    }
                    match stream {
                        // error.log：跨模块，只收 WARN/ERROR
                        Stream::Error => lv <= tracing::Level::WARN,
                        s if route => stream_for_target(meta.target()) == s,
                        _ => true,
                    }
                }))
                .boxed(),
        );
    };

    if cfg.log.split {
        for stream in Stream::SPLIT {
            push_layer(stream, true, rt.clone(), &mut file_layers, &mut guards);
        }
        push_layer(
            Stream::Error,
            true,
            rt.clone(),
            &mut file_layers,
            &mut guards,
        );
    } else {
        // 兼容模式：单文件 minibot.log（老行为，一行配置即可回退）
        push_layer(
            Stream::Main,
            false,
            rt.clone(),
            &mut file_layers,
            &mut guards,
        );
    }

    // 折叠只判一次：包在整组文件层外面
    let file_layer = file_layers.with_filter(DedupFilter(dedupe));

    // 顺序关键：文件层（含折叠）必须先挂到 `Registry` 上，console 再叠其上。
    // 反过来的话 `Filtered<Vec<Box<dyn Layer<Registry>>>, ..>` 需要实现
    // `Layer<Layered<console, Registry>>`，而内部盒子只对 `Registry` 实现，编译会失败。
    if crate::service::is_background() {
        tracing_subscriber::registry().with(file_layer).init();
    } else {
        // 前台再加 console 一份（console 不折叠，保持人眼可见的实时输出）
        tracing_subscriber::registry()
            .with(file_layer)
            .with(
                fmt::layer()
                    .with_target(true)
                    .with_line_number(true)
                    .boxed(),
            )
            .init();
    }
    guards
}

/// 后台任务：折叠汇总上报 + 旧日志 gzip 归档。
pub fn start_background_tasks(hot: Arc<crate::hotcfg::HotCfg>) {
    if let Some(rt) = runtime() {
        let state = rt.dedupe();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(30)).await;
                if state.window_ms() == 0 {
                    continue;
                }
                for (target, level, count) in state.drain() {
                    tracing::warn!(
                        target: DEDUP_TARGET,
                        "自上次汇总以来，{target} 的 {} 级日志折叠了 {count} 条（折叠窗口 {}s，同 target 同级别只留首条）",
                        level_name(level),
                        state.window_ms() / 1000,
                    );
                }
            }
        });
    }

    tokio::spawn(async move {
        loop {
            let cfg = hot.get();
            let stats = compress_old_logs(&cfg);
            if stats.compressed > 0 || stats.removed > 0 {
                tracing::info!(
                    target: "minibot::logging",
                    "旧日志归档：压缩 {} 个、清理 {} 个",
                    stats.compressed,
                    stats.removed
                );
            }
            tokio::time::sleep(Duration::from_secs(3600)).await;
        }
    });
}

/// gzip 归档统计。
#[derive(Debug, Default, PartialEq, Eq)]
pub struct GzStats {
    pub compressed: usize,
    pub removed: usize,
    pub failed: usize,
}

/// 扫描 `<home>/logs`：超期未压缩的按天文件压成 `.gz`，超保留期的 `.gz` 删掉。
pub fn compress_old_logs(cfg: &crate::config::Config) -> GzStats {
    compress_in(
        &crate::service::log_dir(),
        cfg.log.keep_days,
        cfg.log.gz_after_days,
        chrono::Utc::now().date_naive(),
    )
}

/// 收集 `<root>/<YYYY>/<MM>/<DD>` 三层目录（升序）。非日期目录原样跳过。
fn day_dirs(root: &Path) -> Vec<(chrono::NaiveDate, PathBuf)> {
    fn subdirs(dir: &Path) -> Vec<(String, PathBuf)> {
        let Ok(rd) = std::fs::read_dir(dir) else {
            return Vec::new();
        };
        let mut out: Vec<(String, PathBuf)> = rd
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .filter(|p| p.is_dir())
            .filter_map(|p| {
                let name = p.file_name()?.to_string_lossy().to_string();
                Some((name, p))
            })
            .collect();
        out.sort();
        out
    }
    let mut out = Vec::new();
    for (y, ydir) in subdirs(root) {
        if y.len() != 4 || !y.chars().all(|c| c.is_ascii_digit()) {
            continue;
        }
        for (m, mdir) in subdirs(&ydir) {
            if m.len() != 2 || !m.chars().all(|c| c.is_ascii_digit()) {
                continue;
            }
            for (d, ddir) in subdirs(&mdir) {
                if d.len() != 2 || !d.chars().all(|c| c.is_ascii_digit()) {
                    continue;
                }
                let (Ok(y), Ok(m), Ok(d)) = (y.parse::<i32>(), m.parse::<u32>(), d.parse::<u32>())
                else {
                    continue;
                };
                if let Some(date) = chrono::NaiveDate::from_ymd_opt(y, m, d) {
                    out.push((date, ddir));
                }
            }
        }
    }
    out.sort_by_key(|(d, _)| *d);
    out
}

/// 删掉空的「月/年」父目录（日期目录被整删后不留空壳）。
fn prune_empty_parents(day_dir: &Path) {
    for parent in day_dir.ancestors().skip(1).take(2) {
        let Ok(mut rd) = std::fs::read_dir(parent) else {
            break;
        };
        if rd.next().is_some() {
            break;
        }
        drop(rd);
        if std::fs::remove_dir(parent).is_err() {
            break;
        }
    }
}

/// 可测的核心：给定日志根目录、保留天数、归档阈值与"今天"。
///
/// 目录布局是 `logs/<YYYY>/<MM>/<DD>/<prefix>`，归档单位是**那一天**的目录：
/// 超 `keep_days` 的那天目录整个删掉（并顺手清空的月/年目录）；
/// `gz_after_days <= age < keep_days` 的目录内未压缩文件逐个压成 `.gz`（目录保留）。
pub fn compress_in(
    root: &Path,
    keep_days: usize,
    gz_after_days: u64,
    today: chrono::NaiveDate,
) -> GzStats {
    let mut stats = GzStats::default();
    for (date, day_dir) in day_dirs(root) {
        let age = (today - date).num_days();
        if age < 0 {
            continue;
        }
        // 1) 那一天超期 → 整个目录删掉
        if age >= keep_days as i64 {
            if std::fs::remove_dir_all(&day_dir).is_ok() {
                stats.removed += 1;
                prune_empty_parents(&day_dir);
            }
            continue;
        }
        // 2) 到了归档年龄 → 目录内未压缩文件逐个压
        if gz_after_days > 0 && age >= gz_after_days as i64 {
            let Ok(files) = std::fs::read_dir(&day_dir) else {
                continue;
            };
            for f in files.flatten() {
                let path = f.path();
                if !path.is_file() {
                    continue;
                }
                let Some(fname) = path.file_name().map(|n| n.to_string_lossy().to_string()) else {
                    continue;
                };
                if fname.ends_with(".gz") {
                    continue;
                }
                let gz = path.with_file_name(format!("{fname}.gz"));
                match gzip_file(&path, &gz) {
                    Ok(()) => {
                        let _ = std::fs::remove_file(&path);
                        stats.compressed += 1;
                    }
                    Err(e) => {
                        stats.failed += 1;
                        tracing::warn!(
                            target: "minibot::logging",
                            "压缩 {} 失败：{e}",
                            path.display()
                        );
                    }
                }
            }
        }
    }
    stats
}

fn gzip_file(src: &Path, dst: &Path) -> std::io::Result<()> {
    let data = std::fs::read(src)?;
    let tmp = dst.with_extension("gz.tmp");
    {
        let file = std::fs::File::create(&tmp)?;
        let mut enc = GzEncoder::new(file, Compression::default());
        enc.write_all(&data)?;
        enc.finish()?;
    }
    std::fs::rename(&tmp, dst)
}

/// 后台模式标准流指向 NUL，panic 不会出现在任何终端；装 hook 把 panic 落到日志文件。
pub fn install_panic_hook() {
    std::panic::set_hook(Box::new(|info| {
        let bt = std::backtrace::Backtrace::force_capture();
        tracing::error!(target: "panic", "{info}\n{bt}");
        if !crate::service::is_background() {
            eprintln!("{info}");
        }
    }));
}

/// 统一截断工具：日志里只保留前 N 字符，避免大 payload 刷屏。
pub fn truncate(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        s.to_string()
    } else {
        let head: String = s.chars().take(max_chars).collect();
        format!("{head}…({} chars)", s.chars().count())
    }
}

/// 日志文件绝对路径（`<home>/logs/<YYYY>/<MM>/<DD>/<prefix>`），供 CLI 与测试复用。
pub fn log_path(stream: Stream, date: &str) -> PathBuf {
    let mut p = crate::service::log_dir();
    for part in date.split('-') {
        p = p.join(part);
    }
    p.join(stream.prefix())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn targets_route_to_the_right_stream() {
        assert_eq!(stream_for_target("minibot::qq::gateway"), Stream::Qq);
        assert_eq!(stream_for_target("minibot::qq::token"), Stream::Qq);
        assert_eq!(stream_for_target("minibot::llm::client"), Stream::Llm);
        assert_eq!(stream_for_target("minibot::runtime"), Stream::Agent);
        assert_eq!(stream_for_target("minibot::tools::registry"), Stream::Agent);
        assert_eq!(stream_for_target("minibot::planner"), Stream::Agent);
        assert_eq!(stream_for_target("minibot::cron"), Stream::Cron);
        // 未归类模块与第三方 crate 都留在 main
        assert_eq!(stream_for_target("minibot::service"), Stream::Main);
        assert_eq!(stream_for_target("minibot"), Stream::Main);
        assert_eq!(stream_for_target("hyper::proto"), Stream::Main);
        assert_eq!(stream_for_target("panic"), Stream::Main);
    }

    #[test]
    fn stream_names_and_prefixes_are_stable() {
        assert_eq!(Stream::from_name("QQ"), Some(Stream::Qq));
        assert_eq!(Stream::from_name("minibot"), Some(Stream::Main));
        assert_eq!(Stream::from_name("nope"), None);
        assert_eq!(Stream::Main.prefix(), "minibot.log");
        assert_eq!(Stream::Error.prefix(), "error.log");
        assert_eq!(Stream::all_names().len(), 6);
    }

    #[test]
    fn levels_parse_and_fall_back() {
        assert_eq!(parse_level("debug", LevelFilter::INFO), LevelFilter::DEBUG);
        assert_eq!(parse_level(" WARN ", LevelFilter::INFO), LevelFilter::WARN);
        assert_eq!(parse_level("bogus", LevelFilter::INFO), LevelFilter::INFO);
        assert!(is_valid_level("trace"));
        assert!(!is_valid_level("verbose"));
    }

    #[test]
    fn dedupe_folds_repeats_within_the_window() {
        let st = DedupState::new(60);
        assert!(st.allow("minibot::qq::gateway", tracing::Level::ERROR));
        assert!(!st.allow("minibot::qq::gateway", tracing::Level::ERROR));
        assert!(!st.allow("minibot::qq::gateway", tracing::Level::ERROR));
        // 不同 target / 不同级别 / 低于 WARN 都不折叠
        assert!(st.allow("minibot::qq::token", tracing::Level::ERROR));
        assert!(st.allow("minibot::qq::gateway", tracing::Level::WARN));
        assert!(st.allow("minibot::qq::gateway", tracing::Level::INFO));
        let drained = st.drain();
        assert_eq!(drained.len(), 1);
        assert_eq!(drained[0].2, 2);
        // 汇总日志自身永不折叠
        assert!(st.allow(DEDUP_TARGET, tracing::Level::WARN));
        assert!(st.allow(DEDUP_TARGET, tracing::Level::WARN));
        // 关闭后一律放行
        st.set_window_ms(0);
        assert!(st.allow("minibot::qq::gateway", tracing::Level::ERROR));
        assert!(st.allow("minibot::qq::gateway", tracing::Level::ERROR));
    }

    #[test]
    fn writer_puts_entries_in_a_date_directory() {
        let root = crate::testutil::tmp_dir("logdir");
        std::fs::create_dir_all(&root).unwrap();
        let mut w = DateDirWriter::at(root.clone(), Stream::Qq);
        w.write_all(b"hello\n").unwrap();
        w.flush().unwrap();
        let now = chrono::Utc::now();
        let path = root
            .join(now.format("%Y").to_string())
            .join(now.format("%m").to_string())
            .join(now.format("%d").to_string())
            .join(Stream::Qq.prefix());
        assert!(path.is_file(), "应落在 {} 下", path.display());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "hello\n");
        // 同一个写入器继续写：不重开文件、内容追加
        w.write_all(b"world\n").unwrap();
        w.flush().unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "hello\nworld\n");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn date_directories_are_gzipped_then_pruned() {
        let root = crate::testutil::tmp_dir("logzip");
        std::fs::create_dir_all(&root).unwrap();
        let today = chrono::NaiveDate::from_ymd_opt(2026, 11, 23).unwrap();
        let make = |day: &str, name: &str, body: &str| {
            let dir = root.join(day);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join(name), body).unwrap();
        };
        make("2026/11/22", "qq.log", "kept\n"); // age 1：留着
        make("2026/11/10", "qq.log", "archive-me\n"); // age 13：压缩
        make("2026/11/10", "agent.log", "archive-me-too\n"); // 同目录都要压
        make("2025/10/01", "llm.log", "too-old\n"); // 整目录删（跨年）
        std::fs::create_dir_all(root.join("not-a-date")).unwrap();
        std::fs::write(root.join("not-a-date").join("x.log"), "keep\n").unwrap();

        let stats = compress_in(&root, 14, 7, today);
        assert_eq!(stats.compressed, 2, "{stats:?}");
        assert_eq!(stats.removed, 1, "{stats:?}");
        assert!(root.join("2026/11/22/qq.log").exists());
        assert!(!root.join("2026/11/10/qq.log").exists());
        assert!(root.join("2026/11/10/qq.log.gz").exists());
        assert!(root.join("2026/11/10/agent.log.gz").exists());
        // 整目录删后，空的 2025/10 与 2025 被顺手清掉
        assert!(!root.join("2025/10/01").exists());
        assert!(!root.join("2025/10").exists());
        assert!(!root.join("2025").exists());
        assert!(root.join("not-a-date").join("x.log").exists());

        let gz = std::fs::read(root.join("2026/11/10/qq.log.gz")).unwrap();
        let mut out = String::new();
        std::io::Read::read_to_string(&mut flate2::read::GzDecoder::new(&gz[..]), &mut out)
            .unwrap();
        assert_eq!(out, "archive-me\n");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn day_dirs_ignore_non_date_directories() {
        let root = crate::testutil::tmp_dir("logscan");
        std::fs::create_dir_all(root.join("2026/11/23")).unwrap();
        std::fs::create_dir_all(root.join("2026/13/01")).unwrap(); // 非法月份
        std::fs::create_dir_all(root.join("tmp")).unwrap();
        std::fs::create_dir_all(root.join("2026/11/xx")).unwrap();
        let days: Vec<String> = day_dirs(&root)
            .into_iter()
            .map(|(d, _)| d.to_string())
            .collect();
        assert_eq!(days, vec!["2026-11-23".to_string()]);
        let _ = std::fs::remove_dir_all(&root);
    }
}
