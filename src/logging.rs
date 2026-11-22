//! 日志系统：console + 按天滚动文件双写，方便排错。
//! - 级别：`RUST_LOG` 环境变量（默认 `info,minibot=debug`）
//! - 文件：`logs/minibot.log.YYYY-MM-DD`（无 ANSI 颜色，带时间/目标/行号）
//! - 后台模式（`minibot start`）：stdout/stderr 已被父进程重定向到 `logs/minibot.out.log`，
//!   故只装文件层，避免同一份日志写两遍
//! - 返回的 `WorkerGuard` 必须保活到进程退出，否则文件缓冲会丢尾部日志。
//!
//! 注意：`tracing_subscriber` 的 `fmt::Layer<S, ..>` 把被挂载的 Subscriber 类型写进了泛型，
//! 因此只能在**同一条链式表达式内**构造（不能拆成返回 `Layer` 的辅助函数，否则 S 被钉死成
//! `Registry` 而无法叠加到 `Layered<EnvFilter, Registry>` 上）。
use tracing_appender::non_blocking::WorkerGuard;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::{EnvFilter, fmt};

fn filter() -> EnvFilter {
    EnvFilter::try_from_default_env().unwrap_or_else(|_| "info,minibot=debug".into())
}

pub fn init() -> WorkerGuard {
    let appender = tracing_appender::rolling::daily(crate::service::log_dir(), "minibot.log");
    let (writer, guard) = tracing_appender::non_blocking(appender);

    if crate::service::is_background() {
        // 后台：只写文件（stdout 已由父进程落 logs/minibot.out.log）
        tracing_subscriber::registry()
            .with(filter())
            .with(
                fmt::layer()
                    .with_writer(writer)
                    .with_ansi(false)
                    .with_target(true)
                    .with_line_number(true),
            )
            .init();
    } else {
        // 前台：console + 文件双写
        tracing_subscriber::registry()
            .with(filter())
            .with(fmt::layer().with_target(true).with_line_number(true))
            .with(
                fmt::layer()
                    .with_writer(writer)
                    .with_ansi(false)
                    .with_target(true)
                    .with_line_number(true),
            )
            .init();
    }
    guard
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
