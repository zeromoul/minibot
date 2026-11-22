//! Skill（技能）：nanobot 同款渐进式加载方案——无关键词触发，技能清单常驻 system prompt，
//! 由 LLM 自主决定何时 `read_file` 读取技能全文。
//!
//! 目录约定（默认 `skills/`，环境变量 `MINIBOT_SKILLS_DIR` 覆盖）：
//! - 每个技能一个 `.md` 文件（如 `skills/daily-report.md`）；
//! - 文件头 frontmatter（`---` 围起来的 YAML 简表）声明元数据，其余正文为指令：
//!
//! ```text
//! ---
//! name: daily-report
//! description: 汇总今日对话与记忆生成日报
//! always: false        ← true 时全文常驻 system prompt（Active Skills 段）
//! ---
//! （正文：给 LLM 的指令，按需描述步骤、格式、可用工具…）
//! ```
//!
//! 注入规则（nanobot skills.py/context.py 同构）：
//! 1. `always: true` 的技能全文进 system prompt 的 `# Active Skills` 段（每轮可见）；
//! 2. 其余技能只在 system prompt 的 `# Skills` 段列摘要（name — description — path），
//!    并指示 LLM 需要时用 read_file 读全文——渐进式加载，不占每轮 token；
//! 3. 全程无 trigger 关键词匹配，触发决策完全交给模型。

use std::path::PathBuf;
use std::sync::Arc;

/// 一个已加载的技能。
#[derive(Debug, Clone)]
pub struct Skill {
    pub name: String,
    pub description: String,
    /// true = 全文常驻 system prompt（Active Skills 段）
    pub always: bool,
    /// 技能文件相对 skills/ 目录的路径（供摘要展示与 read_file 定位）
    pub file: String,
    /// frontmatter 之后的正文指令
    pub instructions: String,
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
            let file = f
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default();
            match std::fs::read_to_string(&f) {
                Ok(text) => match parse_skill(&text) {
                    Ok(mut skill) => {
                        skill.file = file;
                        set.skills.push(skill);
                    }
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

    /// always=true 技能全文（nanobot load_skills_for_context 同款格式）。
    fn always_context(&self) -> String {
        self.skills
            .iter()
            .filter(|s| s.always)
            .map(|s| format!("### Skill: {}\n\n{}", s.name, s.instructions))
            .collect::<Vec<_>>()
            .join("\n\n---\n\n")
    }

    /// 其余技能摘要（nanobot build_skills_summary 同款格式）。
    fn summary_md(&self) -> String {
        self.skills
            .iter()
            .filter(|s| !s.always)
            .map(|s| format!("- **{}** — {}  `{}`", s.name, s.description, s.file))
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// 组合 system prompt 技能段：Active Skills（always 全文）+ Skills（摘要 + read_file 指引）。
    /// 两者皆空返回空串（无技能零注入）。
    pub fn system_sections(&self) -> String {
        let mut parts: Vec<String> = Vec::new();
        let always = self.always_context();
        if !always.is_empty() {
            parts.push(format!("# Active Skills\n\n{always}"));
        }
        let summary = self.summary_md();
        if !summary.is_empty() {
            parts.push(format!(
                "# Skills\n\n以下技能可扩展你的能力；当任务命中某技能时，先调用 read_file \
                 读取其文件全文，再严格按其中的步骤执行。\n{summary}"
            ));
        }
        parts.join("\n\n")
    }

    pub fn len(&self) -> usize {
        self.skills.len()
    }

    pub fn is_empty(&self) -> bool {
        self.skills.is_empty()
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
    let mut always = false;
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
            "always" => always = v.eq_ignore_ascii_case("true"),
            _ => {}
        }
    }
    if name.is_empty() {
        return Err("frontmatter 缺少 name".into());
    }
    Ok(Skill {
        name,
        description,
        always,
        file: String::new(),
        instructions: body.trim_start().to_string(),
    })
}

/// 环境变量 `MINIBOT_SKILLS_DIR` 覆盖默认 `skills/`。
pub fn skills_dir() -> String {
    std::env::var("MINIBOT_SKILLS_DIR").unwrap_or_else(|_| crate::service::home_path("skills"))
}

/// 运行期共享句柄。
pub type SharedSkills = Arc<SkillSet>;

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = "---\nname: daily-report\ndescription: 生成日报\nalways: false\n---\n1. 召回今日记忆\n2. 按【结论/要点/待办】三段输出";
    const ALWAYS: &str =
        "---\nname: tone\ndescription: 语气规则\nalways: true\n---\n回复永远带一句问候。";

    #[test]
    fn parse_skill_fields() {
        let s = parse_skill(SAMPLE).expect("parse");
        assert_eq!(s.name, "daily-report");
        assert!(!s.always);
        assert!(s.instructions.contains("三段输出"));
        let a = parse_skill(ALWAYS).expect("parse");
        assert!(a.always);
    }

    #[test]
    fn parse_errors() {
        assert!(parse_skill("没有 frontmatter").is_err());
        assert!(parse_skill("---\ndescription: x\n---\nbody").is_err()); // 缺 name
    }

    #[test]
    fn system_sections_split_by_always() {
        let mut set = SkillSet::default();
        set.skills.push(parse_skill(SAMPLE).unwrap());
        set.skills.push(parse_skill(ALWAYS).unwrap());
        set.skills[0].file = "daily-report.md".into();
        let out = set.system_sections();
        assert!(out.contains("# Active Skills"));
        assert!(out.contains("### Skill: tone"));
        assert!(out.contains("# Skills"));
        assert!(out.contains("**daily-report** — 生成日报  `daily-report.md`"));
        assert!(!out.contains("### Skill: daily-report")); // 非 always 不放全文
        // 全 always：无摘要段
        let mut set2 = SkillSet::default();
        set2.skills.push(parse_skill(ALWAYS).unwrap());
        let out2 = set2.system_sections();
        assert!(out2.contains("# Active Skills"));
        assert!(!out2.contains("# Skills"));
        // 空集：零注入
        assert!(SkillSet::default().system_sections().is_empty());
    }
}
