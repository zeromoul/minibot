//! 交互式配置向导（对齐 nanobot `onboard`）：零手填把 bot 跑起来。
//!
//! 设计要点：
//! - **draft 编辑**：全程改内存里的 `Config` 副本，最后一步确认才原子落盘，
//!   中途 Ctrl-C 不会毁掉现有 config.toml。
//! - **登录优先**：QQ 段直接复用扫码接入（`qq::bind`），扫到的 openid 自动写成
//!   第一个管理员——这就是「不用手填 openid」的关键。
//! - **非交互短路**：stdin 不是终端（脚本/CI）时不做任何提问，打印指引后退出，
//!   绝不 hang。
//! - 写盘是**全量默认值 + 用户答案**：文件即文档，用户能直接看到可调项。

use std::io::IsTerminal;
use std::path::Path;

use tracing::info;

use crate::config::Config;
use crate::error::{AppError, AppResult};

/// 读一行（空输入 = 默认值）。
fn ask(label: &str, default: &str) -> String {
    use std::io::Write;
    if default.is_empty() {
        print!("{label}: ");
    } else {
        print!("{label} [{default}]: ");
    }
    let _ = std::io::stdout().flush();
    let mut line = String::new();
    if std::io::stdin().read_line(&mut line).is_err() {
        return default.to_string();
    }
    let v = line.trim().to_string();
    if v.is_empty() { default.to_string() } else { v }
}

/// 读密钥（不回显）。
fn ask_secret(label: &str) -> String {
    match rpassword::prompt_password(format!("{label}: ")) {
        Ok(v) => v.trim().to_string(),
        Err(_) => ask(label, ""),
    }
}

/// y/n 确认。
fn ask_bool(label: &str, default: bool) -> bool {
    let hint = if default { "Y/n" } else { "y/N" };
    let raw = ask(&format!("{label} ({hint})"), "");
    match raw.to_ascii_lowercase().as_str() {
        "" => default,
        "y" | "yes" => true,
        "n" | "no" => false,
        other => other.starts_with('y'),
    }
}

/// `/chat/completions` 连通性 + 鉴权自测（不回显密钥）。
async fn probe_llm(api_base: &str, api_key: &str, model: &str) -> Result<String, String> {
    let url = format!("{}/chat/completions", api_base.trim_end_matches('/'));
    let body = serde_json::json!({
        "model": model,
        "messages": [{"role": "user", "content": "ping"}],
        "max_tokens": 8,
        "stream": false,
    });
    let client = reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(10))
        .timeout(std::time::Duration::from_secs(30))
        .build()
        .map_err(|e| format!("构建 HTTP 客户端失败：{e}"))?;
    let resp = client
        .post(&url)
        .bearer_auth(api_key)
        .json(&body)
        .send()
        .await
        .map_err(|e| format!("请求 {url} 失败：{e}"))?;
    let status = resp.status();
    let text = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        return Err(format!(
            "HTTP {status}：{}",
            crate::logging::truncate(&text, 400)
        ));
    }
    let v: serde_json::Value =
        serde_json::from_str(&text).map_err(|e| format!("响应不是 JSON：{e}"))?;
    let replied = v
        .pointer("/choices/0/message/content")
        .and_then(|x| x.as_str())
        .unwrap_or("");
    Ok(format!(
        "连通正常，模型回：{}",
        crate::logging::truncate(replied, 60)
    ))
}

/// 主流程。`path` 为 config.toml 路径；`force=false` 时保留文件里已有的值作默认。
pub async fn run(path: &Path, force: bool) -> AppResult<()> {
    if !std::io::stdin().is_terminal() {
        println!(
            "非交互环境（stdin 不是终端），跳过向导。\n\
             请直接用 `minibot config refresh` 生成全量默认值，再按 {path_display} 里的注释填写；\n\
             或设置环境变量 MINIBOT_LLM_API_BASE / MINIBOT_LLM_API_KEY / MINIBOT_QQ_APPID / MINIBOT_QQ_APPSECRET。",
            path_display = path.display()
        );
        return Ok(());
    }

    println!("=== minibot 配置向导 ===");
    println!("全程只改内存副本，最后一步确认才写入 {}\n", path.display());

    // 起点：force → 全默认；否则读现有文件（读不到就用默认）
    let mut cfg = if !force && path.exists() {
        match Config::try_load(path) {
            Ok(c) => {
                println!("已读取现有配置（回车 = 保留当前值）\n");
                c
            }
            Err(e) => {
                println!("现有配置不可用，改为从默认值开始：{e}\n");
                Config::default()
            }
        }
    } else {
        Config::default()
    };

    // ── 1/4 LLM ────────────────────────────────────────────────────────────
    println!("[1/4] 模型服务（OpenAI 兼容接口）");
    let base_default = if cfg.llm.api_base.is_empty() {
        "https://api.deepseek.com/v1".to_string()
    } else {
        cfg.llm.api_base.clone()
    };
    cfg.llm.api_base = ask("  接口地址", &base_default);
    let model_default = cfg.llm.model.clone();
    cfg.llm.model = ask("  模型", &model_default);
    if cfg.llm.small_model.trim().is_empty() || force {
        cfg.llm.small_model = cfg.llm.model.clone();
    }
    if cfg.llm.api_key.trim().is_empty() || force {
        let key = ask_secret("  API Key（输入不回显）");
        if !key.is_empty() {
            cfg.llm.api_key = key;
        }
    } else if ask_bool("  已有 API Key，是否替换", false) {
        cfg.llm.api_key = ask_secret("  API Key（输入不回显）");
    }
    if ask_bool("  现在测试连通性", true) {
        print!("  测试中… ");
        match probe_llm(&cfg.llm.api_base, &cfg.llm.api_key, &cfg.llm.model).await {
            Ok(msg) => println!("✅ {msg}"),
            Err(e) => println!("❌ {e}\n     （可以先保存，之后再改；bot 启动会校验）"),
        }
    }
    println!();

    // ── 2/4 QQ ─────────────────────────────────────────────────────────────
    println!("[2/4] QQ 机器人接入");
    let has_qq = !cfg.qq.app_id.trim().is_empty() && !cfg.qq.app_secret.trim().is_empty();
    let want_scan = if has_qq {
        ask_bool("  已有 AppID/Secret，是否重新扫码接入", false)
    } else {
        ask_bool("  现在扫码接入（手机 QQ 扫终端二维码）", true)
    };
    if want_scan {
        println!("  正在申请绑定任务…");
        match crate::qq::bind::run_bind().await {
            Ok(creds) => {
                cfg.qq.app_id = creds.app_id.clone();
                cfg.qq.app_secret = creds.app_secret.clone();
                println!("  ✅ 已扫码，app_id={}", creds.app_id);
                if let Some(openid) = creds.user_openid.as_deref()
                    && !openid.is_empty()
                {
                    // 零手填关键：扫码人直接成为管理员
                    if !cfg.guard.admin_openids.iter().any(|a| a == openid) {
                        cfg.guard.admin_openids.insert(0, openid.to_string());
                    }
                    println!("  ✅ 扫码人已登记为管理员：{openid}");
                }
            }
            Err(e) => {
                println!("  ❌ 扫码失败：{e}");
                if ask_bool("  改用手填 AppID/AppSecret", true) {
                    cfg.qq.app_id = ask("  AppID", &cfg.qq.app_id.clone());
                    cfg.qq.app_secret = ask_secret("  AppSecret（输入不回显）");
                }
            }
        }
    } else {
        cfg.qq.app_id = ask("  AppID", &cfg.qq.app_id.clone());
        if cfg.qq.app_secret.trim().is_empty() || force {
            cfg.qq.app_secret = ask_secret("  AppSecret（输入不回显）");
        }
    }
    cfg.qq.sandbox = ask_bool("  使用沙箱环境", cfg.qq.sandbox);
    println!();

    // ── 3/4 管理员与白名单 ─────────────────────────────────────────────────
    println!("[3/4] 权限");
    let admins = ask(
        "  管理员 openid（逗号分隔，留空=无人可用 shell/spawn_task）",
        &cfg.guard.admin_openids.join(","),
    );
    cfg.guard.admin_openids = admins
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    let allow = ask(
        "  私聊/群白名单 openid（逗号分隔，留空=所有人可用）",
        &cfg.qq.allow_from.join(","),
    );
    cfg.qq.allow_from = allow
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    println!();

    // ── 4/4 存储与并发 ─────────────────────────────────────────────────────
    println!("[4/4] 存储与并发");
    let db_default = cfg.memory.db_path.clone();
    cfg.memory.db_path = ask("  数据库路径", &db_default);
    let sub = ask("  子 Agent 并行数", &cfg.agent.max_subagents.to_string());
    if let Ok(n) = sub.parse::<usize>() {
        cfg.agent.max_subagents = n.max(1);
    }
    let dirs_default = cfg.guard.shell_allow_dirs.join(",");
    let dirs = ask("  shell 允许目录（逗号分隔，绝对路径）", &dirs_default);
    let parsed: Vec<String> = dirs
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if !parsed.is_empty() {
        cfg.guard.shell_allow_dirs = parsed;
    }
    println!();

    // ── 汇总 + 校验 + 落盘 ────────────────────────────────────────────────
    println!("--- 汇总 ---");
    println!(
        "  LLM:     {}({}) @ {} / {}",
        cfg.llm.provider,
        crate::config::resolved_protocol(&cfg.llm),
        cfg.llm.api_base,
        cfg.llm.model
    );
    println!(
        "  API Key: {}",
        if cfg.llm.api_key.is_empty() {
            "（未设置 ❌）".to_string()
        } else {
            mask(&cfg.llm.api_key)
        }
    );
    println!(
        "  QQ:      app_id={} secret={}",
        cfg.qq.app_id,
        if cfg.qq.app_secret.is_empty() {
            "（未设置 ❌）".to_string()
        } else {
            mask(&cfg.qq.app_secret)
        }
    );
    println!("  管理员:  {:?}", cfg.guard.admin_openids);
    println!("  数据库:  {}", cfg.memory.db_path);
    println!("  并发:    subagents={}", cfg.agent.max_subagents);

    let issues = cfg.check();
    let errors: Vec<_> = issues.iter().filter(|i| i.is_error()).collect();
    let warns: Vec<_> = issues.iter().filter(|i| !i.is_error()).collect();
    for w in &warns {
        println!("  ⚠️  {w}");
    }
    for e in &errors {
        println!("  ❌ {e}");
    }

    if !errors.is_empty() && !ask_bool("仍有配置错误，仍然保存吗", false) {
        println!("已放弃保存（原文件未改动）。");
        return Ok(());
    }
    if !ask_bool("写入配置文件", true) {
        println!("已放弃保存（原文件未改动）。");
        return Ok(());
    }

    cfg.save(path)
        .map_err(|e| AppError::ParamError(format!("保存配置失败：{e}")))?;
    println!("\n✅ 已写入 {}", path.display());
    println!("下一步：");
    println!("  minibot config check    # 体检");
    println!("  minibot start           # 后台常驻（或 minibot 前台运行）");
    println!("  minibot logs -f         # 跟随日志");
    info!(path = %path.display(), "配置向导已写入");
    Ok(())
}

/// 掩码：只留首尾各 2 字符，长度固定 8 星，避免泄漏位数。
fn mask(s: &str) -> String {
    let chars: Vec<char> = s.chars().collect();
    if chars.len() <= 4 {
        return "****".into();
    }
    let head: String = chars[..2].iter().collect();
    let tail: String = chars[chars.len() - 2..].iter().collect();
    format!("{head}********{tail}")
}

#[cfg(test)]
mod tests {
    use super::mask;

    #[test]
    fn mask_keeps_ends_only() {
        assert_eq!(mask("sk-1234567890abcdef"), "sk********ef");
        assert_eq!(mask("ab"), "****");
    }
}
