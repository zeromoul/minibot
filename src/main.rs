//! minibot 入口：配置 → （缺 QQ 凭据则扫码绑定）→ 存储 → 运行时装配 → QQ 网关 → 事件消费循环 → 维护循环。
//! QQ 接入：首次运行自动进入扫码绑定（手机 QQ 扫终端二维码），凭据自动写入 config.toml。
//!
//! 子命令（进程生命周期对齐 nanobot gateway）：
//! - `minibot` / `minibot run`：前台运行（Ctrl-C 退出）
//! - `minibot start`：后台运行（关终端不死），`minibot status/stop/restart/logs` 管理
//! - `minibot install-service`：登录自启（Windows 启动文件夹 / Linux systemd user unit）

use std::path::Path;
use std::sync::Arc;

use tracing::{error, info};

use minibot::agent::Supervisor;
use minibot::config::Config;
use minibot::qq::api::QqApi;
use minibot::qq::gateway::Gateway;
use minibot::qq::token::TokenManager;
use minibot::runtime::Runtime;
use minibot::service;
use minibot::store::db::open as db_open;

const EVENT_CONCURRENCY: usize = 8;

enum Cmd {
    Run {
        config: String,
    },
    Start {
        config: String,
    },
    Stop {
        timeout: u64,
    },
    Restart {
        config: String,
        timeout: u64,
    },
    Status,
    Logs {
        lines: usize,
        follow: bool,
    },
    InstallService {
        config: String,
        name: String,
        dry_run: bool,
    },
    UninstallService {
        name: String,
        dry_run: bool,
    },
    Cleanup,
    Help,
}

struct Cli {
    cmd: Cmd,
}

impl Cli {
    fn parse(argv: &[String]) -> Result<Self, String> {
        let mut config = "config.toml".to_string();
        let mut name = "minibot".to_string();
        let mut timeout = service::DEFAULT_STOP_TIMEOUT_SECS;
        let mut lines = 50usize;
        let mut follow = true;
        let mut dry_run = false;
        let mut positional: Vec<String> = Vec::new();

        let mut i = 0;
        while i < argv.len() {
            let a = &argv[i];
            match a.as_str() {
                "--config" | "-c" => {
                    config = argv.get(i + 1).ok_or("--config 需要一个路径参数")?.clone();
                    i += 2;
                }
                "--name" => {
                    name = argv.get(i + 1).ok_or("--name 需要一个名称参数")?.clone();
                    i += 2;
                }
                "--timeout" => {
                    timeout = argv
                        .get(i + 1)
                        .ok_or("--timeout 需要秒数")?
                        .parse()
                        .map_err(|_| "--timeout 需要整数秒")?;
                    i += 2;
                }
                "--lines" | "-n" => {
                    lines = argv
                        .get(i + 1)
                        .ok_or("--lines 需要行数")?
                        .parse()
                        .map_err(|_| "--lines 需要整数")?;
                    i += 2;
                }
                "--follow" | "-f" => {
                    follow = true;
                    i += 1;
                }
                "--no-follow" => {
                    follow = false;
                    i += 1;
                }
                "--dry-run" => {
                    dry_run = true;
                    i += 1;
                }
                "--help" | "-h" | "help" => {
                    positional.push("help".to_string());
                    i += 1;
                }
                other if other.starts_with('-') => {
                    return Err(format!("未知参数: {other}"));
                }
                other => {
                    positional.push(other.to_string());
                    i += 1;
                }
            }
        }

        let sub = positional.first().map(|s| s.as_str()).unwrap_or("run");
        let cmd = match sub {
            "run" | "" => Cmd::Run { config },
            "start" | "background" | "bg" => Cmd::Start { config },
            "stop" => Cmd::Stop { timeout },
            "restart" => Cmd::Restart { config, timeout },
            "status" | "ps" => Cmd::Status,
            "logs" | "log" => Cmd::Logs { lines, follow },
            "install-service" => Cmd::InstallService {
                config,
                name,
                dry_run,
            },
            "uninstall-service" => Cmd::UninstallService { name, dry_run },
            "cleanup" => Cmd::Cleanup,
            "help" => Cmd::Help,
            other => return Err(format!("未知子命令: {other}")),
        };
        Ok(Self { cmd })
    }
}

fn print_help() {
    println!(
        "minibot —— QQ 机器人 Agent\n\
         \n\
         用法: minibot [子命令] [选项]\n\
         \n\
         子命令:\n\
         \x20 run                 前台运行（默认；Ctrl-C 停止）\n\
         \x20 start               后台运行（关终端不死）\n\
         \x20 status              查看后台运行状态\n\
         \x20 stop                优雅停止后台进程（超时后强杀进程树）\n\
         \x20 restart             重启后台进程\n\
         \x20 logs                查看日志（默认跟随）\n\
         \x20 install-service     安装登录自启（Windows 启动文件夹 / Linux systemd user）\n\
         \x20 uninstall-service   卸载登录自启\n\
         \x20 cleanup             清理残留状态/锁文件\n\
         \n\
         选项:\n\
         \x20 -c, --config <PATH> 配置文件（默认 config.toml）\n\
         \x20 --name <NAME>       服务名（默认 minibot）\n\
         \x20 --timeout <SECS>    停止等待秒数（默认 20）\n\
         \x20 -n, --lines <N>     日志行数（默认 50）\n\
         \x20 -f, --follow        跟随日志（logs 默认开启）\n\
         \x20 --dry-run           只打印服务安装动作，不执行\n"
    );
}

fn print_status() {
    let view = service::status();
    match &view.state {
        None => println!("状态: 未在后台运行（无 run/minibot.json）"),
        Some(st) => {
            println!(
                "状态: {}",
                if view.running {
                    "运行中"
                } else {
                    "未运行（状态文件残留，可执行 minibot cleanup）"
                }
            );
            println!("pid:      {}", st.pid);
            println!("启动时间: {}", st.started_at);
            println!("平台:     {}", st.platform);
            println!("配置:     {}", st.config_path);
            println!("可执行:   {}", st.exe);
            println!("日志:     {}", st.log_path);
        }
    }
}

#[tokio::main]
async fn main() {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    let cli = match Cli::parse(&argv) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("参数错误: {e}\n");
            print_help();
            std::process::exit(2);
        }
    };

    match cli.cmd {
        Cmd::Help => print_help(),
        Cmd::Status => print_status(),
        Cmd::Cleanup => println!("{}", service::cleanup_stale()),
        Cmd::Logs { lines, follow } => {
            if follow {
                if let Err(e) = service::follow_logs(lines) {
                    eprintln!("{e}");
                    std::process::exit(1);
                }
            } else {
                match service::read_log_tail(lines) {
                    Ok(t) => println!("{t}"),
                    Err(e) => {
                        eprintln!("{e}");
                        std::process::exit(1);
                    }
                }
            }
        }
        Cmd::Stop { timeout } => match service::stop(timeout) {
            Ok(msg) => println!("{msg}"),
            Err(e) => {
                eprintln!("停止失败: {e}");
                std::process::exit(1);
            }
        },
        Cmd::Start { config } => match service::start_background(&config) {
            Ok(out) => {
                if out.already_running {
                    println!("已在后台运行（pid={}），无需重复启动", out.pid);
                } else {
                    println!("已在后台启动（pid={}）", out.pid);
                }
                println!("日志: {}", out.log_path.display());
                println!("管理: minibot status | minibot logs | minibot stop");
            }
            Err(e) => {
                eprintln!("后台启动失败: {e}");
                std::process::exit(1);
            }
        },
        Cmd::Restart { config, timeout } => {
            let _ = service::stop(timeout);
            match service::start_background(&config) {
                Ok(out) => println!(
                    "已重启后台进程（pid={}），日志: {}",
                    out.pid,
                    out.log_path.display()
                ),
                Err(e) => {
                    eprintln!("重启失败: {e}");
                    std::process::exit(1);
                }
            }
        }
        Cmd::InstallService {
            config,
            name,
            dry_run,
        } => match service::install_service(&config, &name, dry_run) {
            Ok(msg) => println!("{msg}"),
            Err(e) => {
                eprintln!("安装服务失败: {e}");
                std::process::exit(1);
            }
        },
        Cmd::UninstallService { name, dry_run } => {
            match service::uninstall_service(&name, dry_run) {
                Ok(msg) => println!("{msg}"),
                Err(e) => {
                    eprintln!("卸载服务失败: {e}");
                    std::process::exit(1);
                }
            }
        }
        Cmd::Run { config } => run_foreground(config).await,
    }
}

async fn run_foreground(cfg_path: String) {
    // 0) 单实例保护：后台实例在跑时拒绝再起一个（双实例会抢同一条 WS + 同一份 DB）
    if !service::is_spawned()
        && let Some(st) = service::running_instance()
    {
        eprintln!(
            "已有实例在运行（pid={}，启动于 {}）。\n如需重启：minibot restart；先停止：minibot stop",
            st.pid, st.started_at
        );
        std::process::exit(3);
    }

    // 日志：console + logs/ 按天滚动文件；后台模式下跳过 console（stdout 已被父进程重定向到 out.log）
    let _log_guard = minibot::logging::init();
    minibot::logging::install_panic_hook();

    // 1) 配置（toml + env 覆盖）
    let mut cfg = match Config::load(Path::new(&cfg_path)) {
        Ok(c) => Arc::new(c),
        Err(e) => {
            eprintln!("配置加载失败: {e}");
            eprintln!(
                "请先复制 config.example.toml → config.toml，填 LLM api_key（QQ 凭据可扫码自动获取）。"
            );
            std::process::exit(2);
        }
    };
    if cfg.qq.app_id.is_empty() || cfg.qq.app_secret.is_empty() {
        // 扫码绑定（对齐 openclaw-qqbot 的 q.qq.com/lite 协议）：无需手动填 AppID/AppSecret
        eprintln!(
            "config.qq.app_id / app_secret 为空，进入扫码绑定流程（用手机 QQ 扫终端二维码即可）……"
        );
        match minibot::qq::bind::run_bind().await {
            Ok(creds) => {
                match minibot::qq::bind::save_credentials(
                    &cfg_path,
                    &creds.app_id,
                    &creds.app_secret,
                    creds.user_openid.as_deref(),
                ) {
                    Ok(path) => {
                        eprintln!(
                            "凭据已写入 {path}（app_id={}），扫码人已登记为管理员（user_openid={}），重新加载配置……",
                            creds.app_id,
                            creds.user_openid.as_deref().unwrap_or("未知")
                        );
                        cfg = match Config::load(Path::new(&cfg_path)) {
                            Ok(c) => Arc::new(c),
                            Err(e) => {
                                eprintln!("重载配置失败: {e}");
                                std::process::exit(2);
                            }
                        };
                    }
                    Err(e) => {
                        eprintln!("凭据写入 {cfg_path} 失败: {e}");
                        std::process::exit(2);
                    }
                }
            }
            Err(e) => {
                eprintln!("扫码绑定失败: {e}");
                eprintln!(
                    "可改用手动方式：在 q.qq.com 控制台复制 AppID/AppSecret 填入 config.toml。"
                );
                std::process::exit(2);
            }
        }
    }
    if cfg.llm.api_base.is_empty() || cfg.llm.api_key.is_empty() {
        eprintln!(
            "config.llm.api_base / api_key 为空；bot 将无法生成回复（工具调用与规划同样依赖 LLM）。"
        );
        std::process::exit(2);
    }

    // 2) 存储（WAL 单写者）
    let db = match db_open(Path::new(&cfg.memory.db_path)) {
        Ok(d) => Arc::new(d),
        Err(e) => {
            error!("数据库打开失败: {e}");
            std::process::exit(2);
        }
    };

    // 3) QQ API + Token + 网关
    let token = Arc::new(TokenManager::new(
        cfg.qq.app_id.clone(),
        cfg.qq.app_secret.clone(),
    ));
    let api = Arc::new(QqApi::new(cfg.qq.sandbox, token));
    let (gateway, mut ev_rx, stop_tx) =
        Gateway::new(api.clone(), cfg.qq.intents, cfg.qq.heartbeat_ms);
    tokio::spawn(async move {
        gateway.run().await;
    });

    // 4) 运行时装配（内置工具 + MCP）
    let rt = match Runtime::new((*cfg).clone(), db.clone(), api.clone()).await {
        Ok(r) => r,
        Err(e) => {
            error!("运行时装配失败: {e}");
            std::process::exit(2);
        }
    };

    // 5) 维护循环（孤儿任务回收 + 遗忘扫描）
    let sup = Supervisor::new(db.clone(), "supervisor");
    tokio::spawn(minibot::runtime::maintenance_loop(
        db.clone(),
        cfg.clone(),
        sup,
    ));

    // 5.5) 子 Agent worker 循环 ×N 并行实例（N=[agent].max_subagents，各自拉自己信箱）
    for i in 1..=cfg.agent.max_subagents.max(1) {
        tokio::spawn(rt.clone().subagent_worker_loop(format!("worker-{i}")));
    }

    // 5.6) 定时任务调度循环（cron/heartbeat，30s tick）
    tokio::spawn(rt.clone().cron_loop());

    // 5.7) 停止标志轮询（`minibot stop` 落 run/minibot.stop；后台模式的主流优雅退出路径）
    {
        let stop_tx = stop_tx.clone();
        tokio::spawn(service::watch_stop_file(move || {
            info!("收到停止标志（run/minibot.stop），优雅退出");
            let _ = stop_tx.send(true);
            std::process::exit(0);
        }));
    }

    // 6) Ctrl-C 收尾
    {
        let stop_tx = stop_tx.clone();
        tokio::spawn(async move {
            let _ = tokio::signal::ctrl_c().await;
            info!("收到 Ctrl-C，退出");
            let _ = stop_tx.send(true);
            std::process::exit(0);
        });
    }

    // 7) 事件消费主循环：并发上限 8，逐事件 spawn
    info!(
        "minibot 已启动（sandbox={}，mcp 服务器 {} 个），等待 QQ 事件…",
        cfg.qq.sandbox,
        cfg.mcp.len()
    );
    let sem = Arc::new(tokio::sync::Semaphore::new(EVENT_CONCURRENCY));
    while let Some(ev) = ev_rx.recv().await {
        let permit = match sem.clone().acquire_owned().await {
            Ok(p) => p,
            Err(_) => break,
        };
        let rt = rt.clone();
        tokio::spawn(async move {
            rt.handle_event(ev).await;
            drop(permit);
        });
    }
    error!("网关事件流已关闭，minibot 退出");
}
