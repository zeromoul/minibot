//! Skill（技能）：Markdown 指令包，按触发词命中后注入 prompt。
//!
//! 目录约定（默认 `skills/`，环境变量 `MINIBOT_SKILLS_DIR` 覆盖）：
//! - 每个技能一个 `.md` 文件（如 `skills/daily-report.md`）；
//! - 文件头 frontmatter（`---` 围起来的 YAML 简表）声明元数据，其余正文为指令：
//!
//! ```text
//! ---
//! name: daily-report
//! description: 汇总今日对话与记忆生成日报
//! trigger: 日报|今日总结|daily report
//! ---
//! （正文：给 LLM 的指令，按需描述步骤、格式、可用工具…）
//! ```
//!
//! 命中规则：`trigger` 为 `|` 分隔的关键词列表，对用户消息做大小写不敏感的包含匹配；
//! 命中后正文整体作为 `<skill>` 段注入（直答注入 prompt，规划任务注入 goal）。
//! 加载失败的单个文件只记 warn，不影响其它技能；目录缺失 = 空技能集（非致命）。

use std::path::PathBuf;
use std::sync::Arc;

/// 一个已加载的技能。
#[derive(Debug, Clone)]
pub struct Skill {
    pub name: String,
    pub description: String,
    /// 触发关键词（小写），任一包含命中即触发
    pub triggers: Vec<String>,
    /// frontmatter 之后的正文指令
    pub instructions: String,
}

impl Skill {
    /// 用户消息是否命中触发词（不区分大小写的包含匹配）。
    pub fn matches(&self, text: &str) -> bool {
        let lower = text.to_lowercase();
        self.triggers
            .iter()
            .any(|t| !t.is_empty() && lower.contains(t))
    }
}

/// 技能集合：启动时从目录加载一次，运行期只读。
#[derive(Debug, Default)]
pub struct SkillSet {
    skills: Vec<Skill>,
}

impl SkillSet {
    /// 从目录加载全部 `*.md` 技能；目录不存在返回空集。
    pub fn load_dir(dir: &str) -> SkillSet {
        let path = PathBuf::from(dir);
        let mut set = SkillSet::default();
        let Ok(entries) = std::fs::read_dir(&path) else {
            tracing::debug!(dir = %dir, "skills 目录不存在，技能集为空");
            return set;
        };
        let mut files: Vec<PathBuf> = entries
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .filter(|p| p.is_file() && p.extension().is_some_and(|e| e == "md"))
            .collect();
        files.sort();
        for f in files {
            match std::fs::read_to_string(&f) {
                Ok(text) => match parse_skill(&text) {
                    Ok(skill) => set.skills.push(skill),
                    Err(e) => {
                        tracing::warn!(file = %f.display(), err = %e, "技能文件解析失败，跳过")
                    }
                },
                Err(e) => tracing::warn!(file = %f.display(), err = %e, "技能文件读取失败，跳过"),
            }
        }
        tracing::info!(dir = %dir, count = set.skills.len(), "技能集加载完成");
        set
    }

    /// 返回命中的第一个技能（触发词顺序优先）。
    pub fn match_skill(&self, text: &str) -> Option<&Skill> {
        self.skills.iter().find(|s| s.matches(text))
    }

    pub fn len(&self) -> usize {
        self.skills.len()
    }

    pub fn is_empty(&self) -> bool {
        self.skills.is_empty()
    }

    /// 技能清单（供 prompt 列举或排错输出）。
    pub fn summary(&self) -> String {
        self.skills
            .iter()
            .map(|s| format!("- {}: {}", s.name, s.description))
            .collect::<Vec<_>>()
            .join("\n")
    }
}

/// 解析单个技能文件：frontmatter（--- 围栏）+ 正文。
fn parse_skill(text: &str) -> Result<Skill, String> {
    let trimmed = text.trim_start_matches('\u{feff}');
    let rest = trimmed
        .strip_prefix("---")
        .ok_or("缺少 frontmatter 开头 `---`")?;
    let (fm, body) = rest
        .split_once("\n---")
        .ok_or("缺少 frontmatter 结尾 `---`")?;
    let mut name = String::new();
    let mut description = String::new();
    let mut triggers = Vec::new();
    for line in fm.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((k, v)) = line.split_once(':') else {
            continue;
        };
        let v = v.trim().trim_matches('"').trim_matches('\'');
        match k.trim() {
            "name" => name = v.to_string(),
            "description" => description = v.to_string(),
            "trigger" => {
                triggers = v
                    .split('|')
                    .map(|t| t.trim().to_lowercase())
                    .filter(|t| !t.is_empty())
                    .collect();
            }
            _ => {}
        }
    }
    if name.is_empty() {
        return Err("frontmatter 缺少 name".into());
    }
    if triggers.is_empty() {
        return Err("frontmatter 缺少 trigger".into());
    }
    Ok(Skill {
        name,
        description,
        triggers,
        instructions: body.trim_start().to_string(),
    })
}

/// 环境变量 `MINIBOT_SKILLS_DIR` 覆盖默认 `skills/`。
pub fn skills_dir() -> String {
    std::env::var("MINIBOT_SKILLS_DIR").unwrap_or_else(|_| "skills".into())
}

/// 运行期共享句柄。
pub type SharedSkills = Arc<SkillSet>;

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = "---\nname: daily-report\ndescription: 生成日报\ntrigger: 日报|今日总结|Daily Report\n---\n1. 召回今日记忆\n2. 按【结论/要点/待办】三段输出";

    #[test]
    fn parse_and_match() {
        let s = parse_skill(SAMPLE).expect("parse");
        assert_eq!(s.name, "daily-report");
        assert!(s.matches("帮我写个日报"));
        assert!(s.matches("来一份 DAILY REPORT")); // 大小写不敏感
        assert!(!s.matches("随便聊聊"));
        assert!(s.instructions.contains("三段输出"));
    }

    #[test]
    fn parse_errors() {
        assert!(parse_skill("没有 frontmatter").is_err());
        assert!(parse_skill("---\nname: x\n---\nbody").is_err()); // 缺 trigger
    }

    #[test]
    fn set_loading_and_first_match() {
        let mut set = SkillSet::default();
        set.skills.push(parse_skill(SAMPLE).unwrap());
        set.skills.push(
            parse_skill("---\nname: weather\ndescription: 查天气\ntrigger: 天气|weather\n---\n调用 web_fetch").unwrap(),
        );
        assert_eq!(set.len(), 2);
        assert_eq!(set.match_skill("天气怎么样").unwrap().name, "weather");
        assert!(set.match_skill("hello").is_none());
        assert!(set.summary().contains("weather"));
    }
}
