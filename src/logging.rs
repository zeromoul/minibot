//! 日志系统：console + 按天滚动文件双写，方便排错。
//! - 级别：`RUST_LOG` 环境变量（默认 `info,minibot=debug`）
//! - 文件：`logs/minibot.log.YYYY-MM-DD`（无 ANSI 颜色，带时间/目标/行号）
//! - 返回的 `WorkerGuard` 必须保活到进程退出，否则文件缓冲会丢尾部日志。
use tracing_appender::non_blocking::WorkerGuard;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::{EnvFilter, fmt};

pub fn init() -> WorkerGuard {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| "info,minibot=debug".into());
    let console = fmt::layer().with_target(true).with_line_number(true);
    let appender = tracing_appender::rolling::daily("logs", "minibot.log");
    let (file_writer, guard) = tracing_appender::non_blocking(appender);
    let file = fmt::layer()
        .with_writer(file_writer)
        .with_ansi(false)
        .with_target(true)
        .with_line_number(true);
    tracing_subscriber::registry()
        .with(filter)
        .with(console)
        .with(file)
        .init();
    guard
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
