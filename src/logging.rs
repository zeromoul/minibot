//! 日志系统：按模块分流成多个按天滚动文件 + 跨模块 error.log。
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
//! - 级别：`RUST_LOG` 优先生效（全局）；否则用 `[log] level` 作全局地板，
//!   每个流的级别取 `[log.streams.<流>]`，未配置则回落全局。
//! - 轮转：UTC 按天（`Rotation::DAILY`），每流最多保留 `[log].keep_days` 个文件。
//! - 后台模式（`minibot start`）：stdout/stderr 已被父进程落 `minibot.out.log`，
//!   故只装文件层，避免同一份日志写两遍。
//! - `[log] split = false` → 回到单文件 `minibot.log`（逃生门，无需改代码）。
//! - 返回的 `WorkerGuard` 列表必须保活到进程退出，否则文件缓冲会丢尾部日志。
//!
//! 注意：`tracing_subscriber` 的 `fmt::Layer<S, ..>` 把被挂载的 Subscriber 类型写进了泛型，
//! 因此各层统一 `.boxed()` 成 `Box<dyn Layer<Registry>>` 后装进 `Vec` 再挂载
//! （`impl<S, L> Layer<S> for Vec<L>`），不要拆成返回 `Layer` 的辅助函数——那会把 S 钉死成
//! `Registry` 而无法叠加到 `Layered<EnvFilter, Registry>` 上。
use std::path::PathBuf;

use tracing::level_filters::LevelFilter;
use tracing_appender::non_blocking::WorkerGuard;
use tracing_appender::rolling::{Builder, Rotation};
use tracing_subscriber::filter::filter_fn;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::{Layer, Registry, fmt};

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

/// 级别字符串是否合法（供 `Config::check()` 复用，避免两处写法漂移）。
pub fn is_valid_level(s: &str) -> bool {
    matches!(
        s.trim().to_ascii_lowercase().as_str(),
        "off" | "error" | "warn" | "warning" | "info" | "debug" | "trace"
    )
}

fn stream_level(cfg: &crate::config::Config, s: Stream) -> LevelFilter {
    let global = parse_level(&cfg.log.level, LevelFilter::INFO);
    if s == Stream::Error {
        return parse_level(&cfg.log.error_level, LevelFilter::WARN);
    }
    cfg.log
        .streams
        .get(s.name())
        .map(|v| parse_level(v, global))
        .unwrap_or(global)
}

fn build(
    stream: Stream,
    keep_days: usize,
) -> Option<tracing_appender::rolling::RollingFileAppender> {
    Builder::new()
        .rotation(Rotation::DAILY)
        .filename_prefix(stream.prefix())
        .max_log_files(keep_days.max(1))
        .build(crate::service::log_dir())
        .ok()
}

/// 初始化全局 subscriber。返回的 guard 必须存活到进程退出。
///
/// 全局级别地板：`RUST_LOG` 若写成裸级别（如 `debug`）则优先，否则用 `[log] level`；
/// 每个流再叠加自己的级别与 target 归类判断（两重过滤都在 `filter_fn` 里完成，
/// 因为 boxed 的 `dyn Layer<Registry>` 无法再叠加到带全局 EnvFilter 的 Layered 上）。
pub fn init(cfg: &crate::config::Config) -> Vec<WorkerGuard> {
    let mut layers: Vec<Box<dyn Layer<Registry> + Send + Sync>> = Vec::new();
    let mut guards: Vec<WorkerGuard> = Vec::new();

    let floor = std::env::var("RUST_LOG")
        .ok()
        .and_then(|v| {
            let t = v.trim().to_ascii_lowercase();
            if t.contains(',') || t.contains('=') {
                None // 复杂指令交给外部在开发时用 RUST_LOG 直接调 trace 级，这里不解析
            } else if is_valid_level(&t) {
                Some(parse_level(&t, LevelFilter::INFO))
            } else {
                None
            }
        })
        .unwrap_or_else(|| parse_level(&cfg.log.level, LevelFilter::INFO));

    if !crate::service::is_background() {
        // 前台：console 一份（无 ANSI 的文件层另配）
        layers.push(
            fmt::layer()
                .with_target(true)
                .with_line_number(true)
                .boxed(),
        );
    }

    // route=false：不做 target 归类（兼容模式的一次性全量文件）
    let push_layer = |stream: Stream,
                      route: bool,
                      level: LevelFilter,
                      layers: &mut Vec<Box<dyn Layer<Registry> + Send + Sync>>,
                      guards: &mut Vec<WorkerGuard>| {
        if level == LevelFilter::OFF || floor == LevelFilter::OFF {
            return;
        }
        let Some(appender) = build(stream, cfg.log.keep_days) else {
            return;
        };
        let (writer, guard) = tracing_appender::non_blocking(appender);
        guards.push(guard);
        layers.push(
            fmt::layer()
                .with_writer(writer)
                .with_ansi(false)
                .with_target(true)
                .with_line_number(true)
                .with_filter(filter_fn(move |meta| {
                    let lv = *meta.level();
                    if level < lv || floor < lv {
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
            let level = stream_level(cfg, stream);
            push_layer(stream, true, level, &mut layers, &mut guards);
        }
        push_layer(
            Stream::Error,
            true,
            stream_level(cfg, Stream::Error),
            &mut layers,
            &mut guards,
        );
    } else {
        // 兼容模式：单文件 minibot.log（老行为，一行配置即可回退）
        push_layer(
            Stream::Main,
            false,
            stream_level(cfg, Stream::Main),
            &mut layers,
            &mut guards,
        );
    }

    tracing_subscriber::registry().with(layers).init();
    guards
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

/// 日志文件绝对路径（`<home>/logs/<prefix>.<date>`），供 CLI 与测试复用。
pub fn log_path(stream: Stream, date: &str) -> PathBuf {
    crate::service::log_dir().join(format!("{}.{}", stream.prefix(), date))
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
}
