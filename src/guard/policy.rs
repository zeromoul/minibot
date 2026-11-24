//! 工具权限策略：admin 专属清单、免审批清单、按角色的 allowlist。
//!
//! 从 `runtime.rs` 迁出（原 :80-129）。**不改 side_effect**：cron/spawn_task 仍是 Write，
//! 保留串行并发语义；免审批只短路「确认门」，与白名单/并发闸门互相独立。

use crate::config::Config;
use crate::tools::registry::Registry;

pub const ADMIN_ONLY_TOOLS: &[&str] = &[
    "shell",
    "spawn_task",
    "send_to_agent",
    "interrupt_agent",
    "restart_self",
    "recall_message",
    // 技能落盘会改变下一轮的系统提示词，属能力提升，只给管理员。
    "skill_save",
];

/// 免审批工具：这些工具执行前不弹确认卡片。
/// 与 ADMIN_ONLY_TOOLS 独立：admin 专属由白名单层硬拒，本表只管确认门。
/// 注意：不改 side_effect——cron/spawn_task 等仍是 Write，保留串行并发语义。
pub const APPROVAL_FREE_TOOLS: &[&str] = &[
    "cron_create",
    "cron_list",
    "cron_pause",
    "cron_resume",
    "cron_delete",
    "cron_run",
    "spawn_task",
    "send_to_agent",
    "interrupt_agent",
    "read_agent_inbox",
    "remember",
    "recall",
    // 给用户发东西：send_file 是模型主动发附件/图片/语音的唯一工具入口
    "send_file",
    // send_media 的 QQ 工具入口（若将来注册为独立工具，同样免审批）
    "send_media",
];

/// 角色 → allowlist：admin（guard.admin_openids 白名单）拿全集（空 override 语义）；
/// 其他用户剔除 ADMIN_ONLY_TOOLS。execute 与确认放行路径共用。
pub fn allow_for(cfg: &Config, reg: &Registry, user_openid: &str) -> Vec<String> {
    let is_admin = !cfg.guard.admin_openids.is_empty()
        && cfg.guard.admin_openids.iter().any(|a| a == user_openid);
    if is_admin {
        Vec::new()
    } else {
        reg.list()
            .into_iter()
            .filter(|d| !is_admin_only(&d.name))
            .map(|d| d.name.clone())
            .collect()
    }
}

/// admin 专属工具判定（非 admin 的 allowlist 里必须剔除这些）。
pub fn is_admin_only(tool: &str) -> bool {
    ADMIN_ONLY_TOOLS.contains(&tool)
}

/// 免审批工具判定（确认门短路用；与并发闸门/白名单无关）。
pub fn is_approval_free(tool: &str) -> bool {
    APPROVAL_FREE_TOOLS.contains(&tool)
}
