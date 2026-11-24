//! minibot 入口：配置 → （缺 QQ 凭据则扫码绑定）→ 存储 → 运行时装配 → QQ 网关 → 事件消费循环 → 维护循环。
//! QQ 接入：首次运行自动进入扫码绑定（手机 QQ 扫终端二维码），凭据自动写入 config.toml。
//!
//! 子命令（进程生命周期对齐 nanobot gateway）：
//! - `minibot` / `minibot run`：前台运行（Ctrl-C 退出）
//! - `minibot start`：后台运行（关终端不死），`minibot status/stop/restart/logs` 管理
//! - `minibot install-service`：登录自启（Windows 启动文件夹 / Linux systemd user unit）

use std::io::IsTerminal;
use std::path::Path;
use std::sync::Arc;

use tracing::{error, info};

use minibot::agent::Supervisor;
use minibot::config::Config;
use minibot::hotcfg::HotCfg;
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
        stream: Option<String>,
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
    Onboard {
        config: String,
        force: bool,
    },
    Config {
        action: ConfigAct,
        config: String,
    },
    Cleanup,
    Help,
    /// 打印版本与构建目标后退出（`--version` / `-V`）。
    Version,
}

/// `minibot config <action>`
#[derive(Clone, Copy, PartialEq, Eq)]
enum ConfigAct {
    /// 体检：解析 + 逐字段校验
    Check,
    /// 打印生效配置（密钥掩码）
    Show,
    /// 补齐新增默认值（保留现值）
    Refresh,
    /// 触发运行中进程热重载（等价于 touch 配置文件）
    Reload,
}

struct Cli {
    cmd: Cmd,
}

impl Cli {
    fn parse(argv: &[String]) -> Result<Self, String> {
        let mut config = service::default_config_path().to_string_lossy().to_string();
        let mut name = "minibot".to_string();
        let mut timeout = service::DEFAULT_STOP_TIMEOUT_SECS;
        let mut lines = 50usize;
        let mut follow = true;
        let mut stream: Option<String> = None;
        let mut dry_run = false;
        let mut force = false;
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
                "--stream" | "-s" => {
                    stream = Some(
                        argv.get(i + 1)
                            .ok_or("--stream 需要流名（main/qq/llm/agent/cron/error/all）")?
                            .to_string(),
                    );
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
                "--force" => {
                    force = true;
                    i += 1;
                }
                "--help" | "-h" | "help" => {
                    positional.push("help".to_string());
                    i += 1;
                }
                "--version" | "-V" | "version" => {
                    positional.push("version".to_string());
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
            "logs" | "log" => Cmd::Logs {
                lines,
                follow,
                stream,
            },
            "install-service" => Cmd::InstallService {
                config,
                name,
                dry_run,
            },
            "uninstall-service" => Cmd::UninstallService { name, dry_run },
            "onboard" | "init" | "setup" => Cmd::Onboard { config, force },
            "config" | "cfg" => {
                let action = match positional.get(1).map(|s| s.as_str()).unwrap_or("check") {
                    "check" | "verify" | "validate" => ConfigAct::Check,
                    "show" | "print" | "dump" => ConfigAct::Show,
                    "refresh" | "upgrade" | "migrate" => ConfigAct::Refresh,
                    "reload" => ConfigAct::Reload,
                    other => {
                        return Err(format!(
                            "未知 config 动作: {other}（可选 check/show/refresh/reload）"
                        ));
                    }
                };
                Cmd::Config { action, config }
            }
            "cleanup" => Cmd::Cleanup,
            "help" => Cmd::Help,
            "version" => Cmd::Version,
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
         \x20 logs                查看日志（默认跟随 error 流）\n\
         \x20   --stream NAME     日志流：main|qq|llm|agent|cron|error|all（默认 error）\n\
         \x20 install-service     安装登录自启（Windows 启动文件夹 / Linux systemd user）\n\
         \x20 uninstall-service   卸载登录自启\n\
         \x20 onboard             交互式配置向导（LLM + QQ 扫码 + 管理员，零手填）\n\
         \x20 config check        体检配置（逐字段报错/警告）\n\
         \x20 config show         打印生效配置（密钥掩码）\n\
         \x20 config refresh      补齐新增默认值（保留现有值）\n\
         \x20 config reload       让运行中的进程立刻重读配置（默认每 2s 自动）\n\
         \x20 cleanup             清理残留状态/锁文件\n\
         \n\
         选项:\n\
         \x20 -c, --config <PATH> 配置文件（默认 ~/.minibot/config.toml）\n\
         \x20 --name <NAME>       服务名（默认 minibot）\n\
         \x20 --timeout <SECS>    停止等待秒数（默认 20）\n\
         \x20 -n, --lines <N>     日志行数（默认 50）\n\
         \x20 -f, --follow        跟随日志（logs 默认开启）\n\
         \x20 --dry-run           只打印服务安装动作，不执行\n\
         \x20 --force             onboard 时从默认值开始（忽略现有文件）\n"
    );
}

fn print_status() {
    let view = service::status();
    match &view.state {
        None => println!("状态: 未在后台运行（无 ~/.minibot/run/minibot.json）"),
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

    // 所有状态都在 <home>（默认 ~/.minibot）下，先保证目录树存在
    if let Err(e) = service::ensure_home() {
        eprintln!("创建数据目录失败（{}）: {e}", service::home().display());
        std::process::exit(2);
    }

    match cli.cmd {
        Cmd::Help => print_help(),
        Cmd::Version => println!(
            "minibot {} （{} / {}）",
            env!("CARGO_PKG_VERSION"),
            std::env::consts::OS,
            std::env::consts::ARCH
        ),
        Cmd::Status => print_status(),
        Cmd::Cleanup => println!("{}", service::cleanup_stale()),
        Cmd::Logs {
            lines,
            follow,
            stream,
        } => {
            let parsed = match stream.as_deref() {
                None => Some(minibot::logging::Stream::Error),
                Some("all") => None,
                Some(name) => match minibot::logging::Stream::from_name(name) {
                    Some(s) => Some(s),
                    None => {
                        eprintln!(
                            "未知的日志流：{name}（可选 {} / all）",
                            minibot::logging::Stream::all_names().join(" / ")
                        );
                        std::process::exit(2);
                    }
                },
            };
            if follow {
                if let Err(e) = service::follow_logs(parsed, lines) {
                    eprintln!("{e}");
                    std::process::exit(1);
                }
            } else {
                match service::read_log_tail(parsed, lines) {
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
        Cmd::Onboard { config, force } => {
            if let Err(e) = minibot::onboard::run(Path::new(&config), force).await {
                eprintln!("配置向导失败: {e}");
                std::process::exit(1);
            }
        }
        Cmd::Config { action, config } => config_cmd(action, &config),
        Cmd::Run { config } => run_foreground(config).await,
    }
}

/// `minibot config <action>`：全部走同一套 try_load 诊断（与启动路径一致）。
fn config_cmd(action: ConfigAct, config: &str) {
    let path = Path::new(config);
    match action {
        ConfigAct::Check => match Config::try_load(path) {
            Ok(cfg) => {
                println!("✅ 配置可用：{}", path.display());
                let warns: Vec<_> = cfg.check().into_iter().filter(|i| !i.is_error()).collect();
                if warns.is_empty() {
                    println!("   无警告");
                } else {
                    for w in warns {
                        println!("   - {w}");
                    }
                }
                println!(
                    "   LLM: {}({}) @ {} / {}    QQ: {}    DB: {}",
                    cfg.llm.provider,
                    minibot::config::resolved_protocol(&cfg.llm),
                    if cfg.llm.api_base.is_empty() {
                        "（供应商默认地址）"
                    } else {
                        &cfg.llm.api_base
                    },
                    cfg.llm.model,
                    if cfg.qq.app_id.is_empty() {
                        "（待扫码）"
                    } else {
                        &cfg.qq.app_id
                    },
                    cfg.memory.db_path
                );
            }
            Err(e) => {
                eprintln!("❌ 配置不可用：{e}");
                std::process::exit(2);
            }
        },
        ConfigAct::Show => match Config::try_load(path) {
            Ok(cfg) => {
                let text = match cfg.to_value() {
                    Ok(mut v) => {
                        mask_secrets(&mut v, "");
                        toml::to_string_pretty(&v).unwrap_or_default()
                    }
                    Err(e) => {
                        eprintln!("序列化失败：{e}");
                        std::process::exit(2);
                    }
                };
                println!(
                    "# 生效配置（${{ENV}} 已展开、密钥已掩码；来源 {}）",
                    path.display()
                );
                println!("{text}");
            }
            Err(e) => {
                eprintln!("❌ 配置不可用：{e}");
                std::process::exit(2);
            }
        },
        ConfigAct::Refresh => match minibot::config::refresh_file(path) {
            Ok(added) => {
                if added.is_empty() {
                    println!("✅ {} 已是最新（无新增字段）", path.display());
                } else {
                    println!("✅ 已补 {} 个新增字段：", added.len());
                    for a in added {
                        println!("   + {a}");
                    }
                }
            }
            Err(e) => {
                eprintln!("补齐失败：{e}");
                std::process::exit(1);
            }
        },
        ConfigAct::Reload => {
            // watcher 每 2s 轮询 mtime；重写自身即 bump mtime（内容不变）
            match std::fs::read_to_string(path) {
                Ok(text) => match minibot::config::write_atomic(path, &text) {
                    Ok(()) => println!(
                        "已触发重载（运行中进程最多 2s 内生效；冷区字段需 minibot restart）"
                    ),
                    Err(e) => {
                        eprintln!("触发失败：{e}");
                        std::process::exit(1);
                    }
                },
                Err(e) => {
                    eprintln!("读取 {} 失败：{e}", path.display());
                    std::process::exit(1);
                }
            }
        }
    }
}

/// 掩码密钥字段（show 用）：只留首尾，长度固定。
fn mask_secrets(v: &mut toml::Value, prefix: &str) {
    const SECRET_KEYS: &[&str] = &[
        "api_key",
        "app_secret",
        "embed_api_key",
        "token",
        "token_issue_secret",
    ];
    match v {
        toml::Value::Table(t) => {
            for (k, child) in t.iter_mut() {
                let p = if prefix.is_empty() {
                    k.clone()
                } else {
                    format!("{prefix}.{k}")
                };
                if SECRET_KEYS.contains(&k.as_str())
                    && let toml::Value::String(sv) = child
                    && !sv.is_empty()
                {
                    let chars: Vec<char> = sv.chars().collect();
                    let masked = if chars.len() <= 4 {
                        "****".to_string()
                    } else {
                        let head: String = chars[..2].iter().collect();
                        let tail: String = chars[chars.len() - 2..].iter().collect();
                        format!("{head}********{tail}")
                    };
                    *sv = masked;
                } else {
                    mask_secrets(child, &p);
                }
            }
        }
        toml::Value::Array(items) => {
            for (i, child) in items.iter_mut().enumerate() {
                mask_secrets(child, &format!("{prefix}[{i}]"));
            }
        }
        _ => {}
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

    // 1) 配置（toml + ${ENV} + env 覆盖 + 逐字段校验）
    //    首次运行（无配置文件）且是交互终端 → 直接进向导，零手填。
    if !Path::new(&cfg_path).exists() && std::io::stdin().is_terminal() && !service::is_background()
    {
        println!(
            "未找到 {}，进入首次配置向导（Ctrl-C 可随时放弃）……\n",
            cfg_path
        );
        if let Err(e) = minibot::onboard::run(Path::new(&cfg_path), true).await {
            eprintln!("配置向导失败: {e}");
            std::process::exit(2);
        }
    }
    let mut cfg = match Config::try_load(Path::new(&cfg_path)).map_err(|e| e.to_string()) {
        Ok(c) => Arc::new(c),
        Err(e) => {
            eprintln!("配置加载失败: {e}");
            eprintln!(
                "下一步：`minibot onboard`（选模型 + 扫码，零手填），或参照 config.example.toml 手写配置。"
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
                        cfg = match Config::try_load(Path::new(&cfg_path)) {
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
    // 日志：console + 按流分流文件（配置就绪后才能用 [log] 段）；后台模式只装文件层
    let _log_guards = minibot::logging::init(&cfg);
    minibot::logging::install_panic_hook();

    if cfg.llm.api_base.is_empty() || cfg.llm.api_key.is_empty() {
        eprintln!(
            "config.llm.api_base / api_key 为空；bot 将无法生成回复（工具调用与规划同样依赖 LLM）。"
        );
        std::process::exit(2);
    }

    // 1.9) 热配置：之后所有读取都走 hot.get()，文件改动 2s 内自动生效
    let hot = HotCfg::new((*cfg).clone(), Path::new(&cfg_path).to_path_buf());
    let _watcher = minibot::hotcfg::spawn_watcher(hot.clone());

    // 启动自检：技能目录制发现结果（每轮还会重扫，这里给运维一个确定的基线）
    {
        let skills_cfg = minibot::skills::SkillsCfg {
            workspace: cfg.skills.dir.clone(),
            builtin: cfg.skills.builtin_dir.clone(),
            disabled: cfg.agent.disabled_skills.clone(),
            check_requirements: cfg.skills.check_requirements,
        };
        let set = minibot::skills::SkillSet::load(&skills_cfg);
        tracing::info!(
            count = set.len(),
            dir = %cfg.skills.dir,
            names = ?set.names(),
            "技能已加载（目录制）"
        );
    }
    // 日志折叠汇总 + 旧文件 gzip 归档
    minibot::logging::start_background_tasks(hot.clone());
    info!(path = %cfg_path, "配置热重载已启用（冷区字段改动会提示重启）");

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
    let rt = match Runtime::new(hot.clone(), db.clone(), api.clone()).await {
        Ok(r) => r,
        Err(e) => {
            error!("运行时装配失败: {e}");
            std::process::exit(2);
        }
    };

    // 5) 维护循环（孤儿任务回收 + 遗忘扫描）
    let sup = Supervisor::new(db.clone(), "supervisor");
    tokio::spawn(minibot::dream::maintenance_loop(
        db.clone(),
        hot.clone(),
        sup,
    ));

    // 5.45) 启动自愈：上次被强杀/断电时有「用户消息已落库、助手没回」的半截对话 → 发回执
    tokio::spawn(rt.clone().notify_interrupted());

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
