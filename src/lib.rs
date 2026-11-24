//! minibot crate root。QQ 官方机器人 + 多 Agent 协同 + 记忆/知识/防护的最小可运行骨架。
//! 模块接线：事实层见 dist/DESIGN-NOTES.md；各模块设计值均标注来源。

pub mod agent;
pub mod config;
pub mod confirm;
pub mod context;
pub mod cron;
pub mod dream;
pub mod error;
pub mod guard;
pub mod hotcfg;
pub mod knowledge;
pub mod llm;
pub mod logging;
pub mod onboard;
pub mod persona;
pub mod planner;
pub mod qq;
pub mod runtime;
pub mod service;
pub mod skills;
pub mod store;
#[cfg(test)]
pub mod testutil;
pub mod tools;
