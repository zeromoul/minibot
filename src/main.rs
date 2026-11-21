//! minibot 入口：配置 → （缺 QQ 凭据则扫码绑定）→ 存储 → 运行时装配 → QQ 网关 → 事件消费循环 → 维护循环。
//! QQ 接入：首次运行自动进入扫码绑定（手机 QQ 扫终端二维码），凭据自动写入 config.toml。

use std::path::Path;
use std::sync::Arc;

use tracing::{error, info};

use minibot::agent::Supervisor;
use minibot::config::Config;
use minibot::qq::api::QqApi;
use minibot::qq::gateway::Gateway;
use minibot::qq::token::TokenManager;
use minibot::runtime::Runtime;
use minibot::store::db::open as db_open;

const EVENT_CONCURRENCY: usize = 8;

#[tokio::main]
async fn main() {
    // 日志：console + logs/ 按天滚动文件；guard 必须保活到进程退出
    let _log_guard = minibot::logging::init();

    // 1) 配置（toml + env 覆盖）
    let mut cfg = match Config::load(Path::new("config.toml")) {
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
                    "config.toml",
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
                        cfg = match Config::load(Path::new("config.toml")) {
                            Ok(c) => Arc::new(c),
                            Err(e) => {
                                eprintln!("重载配置失败: {e}");
                                std::process::exit(2);
                            }
                        };
                    }
                    Err(e) => {
                        eprintln!("凭据写入 config.toml 失败: {e}");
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
