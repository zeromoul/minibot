//! Skill（技能）：目录制渐进式加载（nanobot 同构）。
//!
//! 布局：每个技能一个目录，指令写在 `SKILL.md`。**只认目录制**，扁平的
//! `<name>.md` 不再被识别（升级前的扁平技能需要手工搬进目录）。
//!
//! ```text
//! <root>/<name>/SKILL.md
//! ---
//! name: daily-report            # 可省略，缺省取目录名
//! description: 汇总今日对话生成日报
//! always: false                 # true = 全文常驻 system prompt（Active Skills 段）
//! requires:                     # 可选：缺依赖时该技能不进清单（运维检查见 check_requirements）
//!   bins: [git, jq]
//!   env: [DEEPSEEK_API_KEY]
//! ---
//! （正文：步骤、输出格式、可调用工具…）
//! ```
//!
//! 两层来源，同名以 workspace 优先：
//! - workspace：`MINIBOT_SKILLS_DIR` 或 `<home>/skills`
//! - builtin：`[skills] builtin_dir`（`MINIBOT_SKILLS_BUILTIN`），空串=关闭
//!
//! 注入规则（nanobot `skills.py`/`context.py` 同构）：
//! 1. `always: true` 的技能全文进 system prompt 的 `# Active Skills` 段；
//! 2. 其余技能只在 `# Skills` 段列摘要（name — description — 目录），模型需要时调
//!    `skill` 工具取全文（或 `read_file` 读 `SKILL.md`，两者都放行）；
//! 3. 无关键词触发，触发决策归模型；用户写的 `$skill-name` 属显式调用，当轮注入全文。
//!
//! **每轮重新扫描**（不缓存）：新增/修改/删除技能下一轮即生效，无需重启。

use crate::error::{AppError, AppResult};
use std::collections::HashSet;
use std::path::{Path, PathBuf};

/// 目录内固定文件名。
pub const SKILL_FILE: &str = "SKILL.md";

/// 技能来源。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkillSource {
    /// 用户/agent 自己写的技能（`<home>/skills`）
    Workspace,
    /// 随发行版附带的技能（`<home>/skills-builtin`）
    Builtin,
}

impl SkillSource {
    pub fn label(self) -> &'static str {
        match self {
            SkillSource::Workspace => "workspace",
            SkillSource::Builtin => "builtin",
        }
    }
}

/// 一个已加载的技能。
#[derive(Debug, Clone)]
pub struct Skill {
    /// 目录名即技能名（`name:` 字段只能作为别名提示，不改变目录名）
    pub name: String,
    pub description: String,
    /// true = 全文常驻 system prompt
    pub always: bool,
    pub source: SkillSource,
    /// 技能目录绝对路径
    pub dir: String,
    /// frontmatter 之后的正文指令
    pub instructions: String,
    pub requires_bins: Vec<String>,
    pub requires_env: Vec<String>,
    /// 缺失的依赖（`CLI: jq` / `ENV: KEY`），空 = 可用
    pub missing: Vec<String>,
}

impl Skill {
    pub fn available(&self) -> bool {
        self.missing.is_empty()
    }
}

/// 加载参数（由配置派生，避免把 Config 拖进本模块依赖链）。
#[derive(Debug, Clone, Default)]
pub struct SkillsCfg {
    /// workspace 技能根目录（空串=禁用该层）
    pub workspace: String,
    /// builtin 技能根目录（空串=禁用该层）
    pub builtin: String,
    /// 禁用的技能名（按目录名匹配）
    pub disabled: Vec<String>,
    /// 是否按 `requires` 过滤不可用技能
    pub check_requirements: bool,
}

impl SkillsCfg {
    pub fn new(workspace: impl Into<String>) -> Self {
        Self {
            workspace: workspace.into(),
            builtin: String::new(),
            disabled: Vec::new(),
            check_requirements: true,
        }
    }
}

/// 技能集合。
#[derive(Debug, Default, Clone)]
pub struct SkillSet {
    skills: Vec<Skill>,
}

impl SkillSet {
    /// 按配置扫描两层目录；同名以 workspace 优先，禁用名剔除，不可用技能不进集合。
    pub fn load(cfg: &SkillsCfg) -> SkillSet {
        let disabled: HashSet<String> = cfg.disabled.iter().cloned().collect();
        let mut seen: HashSet<String> = HashSet::new();
        let mut skills: Vec<Skill> = Vec::new();
        for (root, source) in [
            (&cfg.workspace, SkillSource::Workspace),
            (&cfg.builtin, SkillSource::Builtin),
        ] {
            if root.trim().is_empty() {
                continue;
            }
            scan_dir(
                root,
                source,
                &disabled,
                cfg.check_requirements,
                &mut seen,
                &mut skills,
            );
        }
        skills.sort_by(|a, b| a.name.cmp(&b.name));
        tracing::info!(
            workspace = %cfg.workspace,
            builtin = %cfg.builtin,
            count = skills.len(),
            "技能集加载完成（目录制）"
        );
        SkillSet { skills }
    }

    /// always=true 技能全文（nanobot `load_skills_for_context` 同款格式）。
    fn always_context(&self) -> String {
        self.skills
            .iter()
            .filter(|s| s.always)
            .map(|s| format!("### Skill: {}\n\n{}", s.name, s.instructions))
            .collect::<Vec<_>>()
            .join("\n\n---\n\n")
    }

    /// 其余技能摘要（nanobot `build_skills_summary` 同款格式）。
    fn summary_md(&self) -> String {
        self.skills
            .iter()
            .filter(|s| !s.always)
            .map(|s| {
                let tag = if s.source == SkillSource::Builtin {
                    "（builtin）"
                } else {
                    ""
                };
                format!("- **{}** — {}  `{}`{}", s.name, s.description, s.dir, tag)
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// 组合技能段：Active Skills（always 全文）+ Skills（摘要 + 取全文指引）。
    pub fn system_sections(&self) -> String {
        let mut parts: Vec<String> = Vec::new();
        let always = self.always_context();
        if !always.is_empty() {
            parts.push(format!("# Active Skills\n\n{always}"));
        }
        let summary = self.summary_md();
        if !summary.is_empty() {
            parts.push(format!(
                "# Skills\n\n以下技能可扩展你的能力。任务命中时先调 `skill` 工具按名字取全文\
                 （或 read_file 读其 SKILL.md），再严格按其中步骤执行。\n{summary}"
            ));
        }
        parts.join("\n\n")
    }

    /// 按名字取技能：大小写不敏感，容错 `$name` / `name` 前缀。
    pub fn get(&self, name: &str) -> Option<&Skill> {
        let want = name.trim().trim_start_matches('$').trim();
        if want.is_empty() {
            return None;
        }
        self.skills
            .iter()
            .find(|s| s.name.eq_ignore_ascii_case(want))
    }

    /// 全部技能（按名字排序）。
    pub fn all(&self) -> &[Skill] {
        &self.skills
    }

    pub fn names(&self) -> Vec<&str> {
        self.skills.iter().map(|s| s.name.as_str()).collect()
    }

    pub fn len(&self) -> usize {
        self.skills.len()
    }

    pub fn is_empty(&self) -> bool {
        self.skills.is_empty()
    }

    /// 单个技能的完整渲染（给 `skill` 工具返回）。
    pub fn render_full(s: &Skill) -> String {
        let mut head = format!(
            "### Skill: {}（来源：{}）\n{}\n目录：{}",
            s.name,
            s.source.label(),
            s.description,
            s.dir
        );
        if !s.requires_bins.is_empty() || !s.requires_env.is_empty() {
            head.push_str(&format!(
                "\nrequires: bins={:?} env={:?}",
                s.requires_bins, s.requires_env
            ));
        }
        if !s.missing.is_empty() {
            head.push_str(&format!("\n缺依赖：{}", s.missing.join("、")));
        }
        format!("{head}\n\n---\n\n{}", s.instructions)
    }

    /// 技能清单（`skill` 工具无参数时返回）。
    pub fn render_list(&self) -> String {
        if self.skills.is_empty() {
            return "（当前没有任何技能：把技能放进 <home>/skills/<name>/SKILL.md）".into();
        }
        self.skills
            .iter()
            .map(|s| {
                format!(
                    "- {}（{}，always={}）— {}",
                    s.name,
                    s.source.label(),
                    s.always,
                    s.description
                )
            })
            .collect::<Vec<_>>()
            .join("\n")
    }
}

/// 扫描一个根目录下的 `<name>/SKILL.md`。
fn scan_dir(
    root: &str,
    source: SkillSource,
    disabled: &HashSet<String>,
    check_requirements: bool,
    seen: &mut HashSet<String>,
    out: &mut Vec<Skill>,
) {
    let root_path = PathBuf::from(root);
    let Ok(entries) = std::fs::read_dir(&root_path) else {
        tracing::debug!(root = %root, "技能根目录不存在，跳过该层");
        return;
    };
    let mut dirs: Vec<PathBuf> = entries
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    dirs.sort();
    for dir in dirs {
        let Some(name) = dir.file_name().map(|n| n.to_string_lossy().to_string()) else {
            continue;
        };
        if disabled.contains(&name) {
            tracing::debug!(skill = %name, "技能被 disabled_skills 禁用，跳过");
            continue;
        }
        if seen.contains(&name) {
            tracing::debug!(skill = %name, "同名技能已由高优先级来源提供，跳过 {}", source.label());
            continue;
        }
        let file = dir.join(SKILL_FILE);
        if !file.is_file() {
            // 目录制：没有 SKILL.md 的目录不是技能（扁平 .md 也不再支持）
            continue;
        }
        let text = match std::fs::read_to_string(&file) {
            Ok(t) => t,
            Err(e) => {
                tracing::warn!(file = %file.display(), err = %e, "技能文件读取失败，跳过");
                continue;
            }
        };
        let mut skill = match parse_skill(&text, &name) {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!(file = %file.display(), err = %e, "技能文件解析失败，跳过");
                continue;
            }
        };
        skill.source = source;
        skill.dir = dir.to_string_lossy().to_string();
        if check_requirements {
            skill.missing = missing_requirements(&skill.requires_bins, &skill.requires_env);
        }
        if !skill.available() {
            tracing::info!(
                skill = %skill.name,
                missing = ?skill.missing,
                "技能依赖未满足，不进清单"
            );
            continue;
        }
        seen.insert(name);
        out.push(skill);
    }
}

/// 解析 `<name>/SKILL.md`：frontmatter（`---` 围栏）+ 正文。
fn parse_skill(text: &str, dir_name: &str) -> Result<Skill, String> {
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
    let mut requires_bins: Vec<String> = Vec::new();
    let mut requires_env: Vec<String> = Vec::new();
    let mut in_requires = false;
    for raw in fm.lines() {
        let line = raw.trim_end();
        let t = line.trim();
        if t.is_empty() || t.starts_with('#') {
            in_requires = false;
            continue;
        }
        let indented = line.starts_with(' ') || line.starts_with('\t');
        if in_requires && indented {
            if let Some((k, v)) = t.split_once(':') {
                match k.trim() {
                    "bins" => requires_bins = parse_list(v),
                    "env" => requires_env = parse_list(v),
                    _ => {}
                }
            }
            continue;
        }
        in_requires = false;
        let Some((k, v)) = t.split_once(':') else {
            continue;
        };
        let value = v.trim().trim_matches('"').trim_matches('\'');
        match k.trim() {
            "name" => name = value.to_string(),
            "description" => description = value.to_string(),
            "always" => always = value.eq_ignore_ascii_case("true"),
            "requires" => in_requires = true,
            _ => {}
        }
    }
    // 名字以目录名为准（目录才是稳定标识）；name 字段只做备注，不一致时提示
    if !name.is_empty() && !name.eq_ignore_ascii_case(dir_name) {
        tracing::debug!(
            dir = %dir_name,
            declared = %name,
            "技能 frontmatter name 与目录名不一致，以目录名为准"
        );
    }
    Ok(Skill {
        name: dir_name.to_string(),
        description,
        always,
        source: SkillSource::Workspace,
        dir: String::new(),
        instructions: body.trim_start().to_string(),
        requires_bins,
        requires_env,
        missing: Vec::new(),
    })
}

/// 解析 `[a, b]` 或 `a, b` 形式的列表。
fn parse_list(raw: &str) -> Vec<String> {
    let s = raw.trim().trim_matches('"').trim_matches('\'');
    let s = s.trim_start_matches('[').trim_end_matches(']');
    s.split(',')
        .map(|x| x.trim().trim_matches('"').trim_matches('\'').to_string())
        .filter(|x| !x.is_empty())
        .collect()
}

/// 缺依赖清单（不 spawn 进程：直接查 PATH 与环境变量）。
fn missing_requirements(bins: &[String], env: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for b in bins {
        if !binary_available(b) {
            out.push(format!("CLI: {b}"));
        }
    }
    for e in env {
        if std::env::var_os(e).is_none() {
            out.push(format!("ENV: {e}"));
        }
    }
    out
}

/// PATH 里能否找到该可执行文件（Windows 补 .exe/.cmd/.bat）。
fn binary_available(bin: &str) -> bool {
    let Some(path) = std::env::var_os("PATH") else {
        return false;
    };
    let exts: Vec<String> = if cfg!(windows) {
        let raw = std::env::var("PATHEXT").unwrap_or_else(|_| ".EXE;.CMD;.BAT".into());
        std::iter::once(String::new())
            .chain(
                raw.split(';')
                    .filter(|e| !e.is_empty())
                    .map(|e| e.to_ascii_lowercase()),
            )
            .collect()
    } else {
        vec![String::new()]
    };
    std::env::split_paths(&path).any(|dir| {
        exts.iter().any(|ext| {
            let mut p = dir.join(bin);
            if !ext.is_empty() && !bin.to_ascii_lowercase().ends_with(ext) {
                p = dir.join(format!("{bin}{ext}"));
            }
            p.is_file()
        })
    })
}

/// 扫描文本里的 `$skill-name` 显式调用，返回命中的技能名（去重、保持出现顺序）。
pub fn explicit_names(text: &str, set: &SkillSet) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let bytes: Vec<char> = text.chars().collect();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == '$' {
            let start = i + 1;
            let mut j = start;
            while j < bytes.len()
                && (bytes[j].is_alphanumeric() || bytes[j] == '_' || bytes[j] == '-')
            {
                j += 1;
            }
            if j > start {
                let name: String = bytes[start..j].iter().collect();
                if let Some(hit) = set.get(&name)
                    && !out.iter().any(|x| x.eq_ignore_ascii_case(&hit.name))
                {
                    out.push(hit.name.clone());
                }
                i = j;
                continue;
            }
        }
        i += 1;
    }
    out
}

/// 显式调用注入块（当轮生效，nanobot `build_explicit_skill_runtime_context` 同构）。
pub fn explicit_block(set: &SkillSet, names: &[String], skip_always: bool) -> Option<String> {
    let parts: Vec<String> = names
        .iter()
        .filter_map(|n| set.get(n))
        .filter(|s| !(skip_always && s.always))
        .map(|s| format!("### Skill: {}\n\n{}", s.name, s.instructions))
        .collect();
    if parts.is_empty() {
        return None;
    }
    Some(format!(
        "[Active Skills — 本轮显式调用，必须遵循]\n{}\n[/Active Skills]",
        parts.join("\n\n---\n\n")
    ))
}

/// 名字规范化：只留 `[A-Za-z0-9_-]`，长度 1..=64；非法返回 None。
pub fn sanitize_name(name: &str) -> Option<String> {
    let cleaned: String = name
        .trim()
        .trim_start_matches('$')
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
        .collect();
    if cleaned.is_empty() || cleaned.len() > 64 {
        None
    } else {
        Some(cleaned)
    }
}

/// 写技能：`<root>/<name>/SKILL.md`（原子写；目录不存在则建）。
/// 已存在则覆盖正文（description/always 由参数决定）。
pub fn save_skill(
    root: &str,
    name: &str,
    description: &str,
    body: &str,
    always: bool,
) -> AppResult<PathBuf> {
    let name = sanitize_name(name).ok_or_else(|| {
        AppError::ParamError("技能名非法：只能用 A-Z a-z 0-9 _ -，长度 1..=64".into())
    })?;
    let dir = Path::new(root).join(&name);
    std::fs::create_dir_all(&dir)
        .map_err(|e| AppError::io_ctx(format!("创建技能目录失败 {dir:?}"), e))?;
    let text = format!(
        "---\nname: {name}\ndescription: {}\nalways: {always}\n---\n\n{}\n",
        description.trim(),
        body.trim()
    );
    let path = dir.join(SKILL_FILE);
    let tmp = dir.join(format!(".{SKILL_FILE}.tmp"));
    std::fs::write(&tmp, text.as_bytes())
        .map_err(|e| AppError::io_ctx(format!("写临时文件失败 {tmp:?}"), e))?;
    std::fs::rename(&tmp, &path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        AppError::io_ctx(format!("替换技能文件失败 {path:?}"), e)
    })?;
    Ok(path)
}

/// 把 Dream 归纳出的 `skill` 条目追加进 `<root>/learned/SKILL.md`（去重）。
///
/// 这是「自进化 → 技能」的落盘路径：模型也可用 `skill_save` 工具手写技能，
/// 两者都写同一套目录制布局，下一轮扫描即生效。
pub fn append_learned(root: &str, items: &[String], max_new: usize) -> AppResult<usize> {
    let dir = Path::new(root).join("learned");
    let path = dir.join(SKILL_FILE);
    let existing = std::fs::read_to_string(&path).unwrap_or_default();
    // 已有正文（frontmatter 之后）
    let body = existing
        .split_once("\n---")
        .map(|(_, b)| b.to_string())
        .unwrap_or_default();
    let mut lines: Vec<String> = body.lines().map(|l| l.to_string()).collect();
    let mut added = 0usize;
    for item in items {
        let line = item.trim();
        if line.is_empty() || added >= max_new {
            continue;
        }
        if lines.iter().any(|l| l.trim() == format!("- {line}")) {
            continue;
        }
        lines.push(format!("- {line}"));
        added += 1;
    }
    if added == 0 {
        return Ok(0);
    }
    let text = lines.join("\n").trim().to_string();
    std::fs::create_dir_all(&dir)
        .map_err(|e| AppError::io_ctx(format!("创建 learned 目录失败 {dir:?}"), e))?;
    let full = format!(
        "---\nname: learned\ndescription: Dream 自动归纳的可复用经验（由 agent 自己维护）\nalways: false\n---\n\n{text}\n"
    );
    let tmp = dir.join(format!(".{SKILL_FILE}.tmp"));
    std::fs::write(&tmp, full.as_bytes())
        .map_err(|e| AppError::io_ctx(format!("写临时文件失败 {tmp:?}"), e))?;
    std::fs::rename(&tmp, &path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        AppError::io_ctx(format!("替换 learned 技能失败 {path:?}"), e)
    })?;
    Ok(added)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_root(tag: &str) -> PathBuf {
        let dir = crate::testutil::tmp_dir(tag);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_skill(root: &Path, name: &str, body: &str) {
        let dir = root.join(name);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(SKILL_FILE), body).unwrap();
    }

    const SAMPLE: &str = "---\ndescription: 生成日报\nalways: false\n---\n1. 召回今日记忆\n2. 按【结论/要点/待办】三段输出";
    const ALWAYS: &str = "---\ndescription: 语气规则\nalways: true\n---\n回复永远带一句问候。";

    #[test]
    fn directory_layout_is_loaded_and_flat_files_are_ignored() {
        let root = tmp_root("skills-dir");
        write_skill(&root, "daily-report", SAMPLE);
        write_skill(&root, "tone", ALWAYS);
        // 扁平 .md 不再支持
        std::fs::write(root.join("legacy.md"), SAMPLE).unwrap();
        let set = SkillSet::load(&SkillsCfg::new(root.to_string_lossy()));
        assert_eq!(set.len(), 2, "只认 <name>/SKILL.md");
        assert!(set.get("daily-report").is_some());
        assert!(set.get("tone").unwrap().always);
        assert!(set.get("legacy").is_none());
        assert_eq!(set.names(), vec!["daily-report", "tone"]);
    }

    #[test]
    fn system_sections_split_by_always() {
        let root = tmp_root("skills-sections");
        write_skill(&root, "daily-report", SAMPLE);
        write_skill(&root, "tone", ALWAYS);
        let text = SkillSet::load(&SkillsCfg::new(root.to_string_lossy())).system_sections();
        let active = text.find("# Active Skills").expect("应有 Active Skills");
        let list = text.find("# Skills").expect("应有 Skills 摘要");
        assert!(active < list);
        let active_part = &text[active..list];
        assert!(active_part.contains("回复永远带一句问候"));
        assert!(!active_part.contains("召回今日记忆"));
        assert!(text[list..].contains("daily-report"));
    }

    #[test]
    fn requires_gate_hides_skills_with_missing_bins() {
        let root = tmp_root("skills-req");
        write_skill(
            &root,
            "needs-jq",
            "---\ndescription: 需要 jq\nalways: false\nrequires:\n  bins: [mini-no-such-bin-xyz]\n  env: [MINIBOT_NO_SUCH_ENV_XYZ]\n---\n正文",
        );
        let gated = SkillSet::load(&SkillsCfg::new(root.to_string_lossy()));
        assert!(gated.get("needs-jq").is_none(), "缺依赖不进清单");

        let mut cfg = SkillsCfg::new(root.to_string_lossy());
        cfg.check_requirements = false;
        let ungated = SkillSet::load(&cfg);
        let s = ungated.get("needs-jq").expect("关闭检查后应可见");
        assert_eq!(s.requires_bins, vec!["mini-no-such-bin-xyz"]);
        assert_eq!(s.requires_env, vec!["MINIBOT_NO_SUCH_ENV_XYZ"]);
    }

    #[test]
    fn builtin_layer_is_fallback_and_workspace_wins() {
        let ws = tmp_root("skills-ws");
        let bi = tmp_root("skills-bi");
        write_skill(&ws, "shared", "---\ndescription: 来自 workspace\n---\nWS");
        write_skill(&bi, "shared", "---\ndescription: 来自 builtin\n---\nBI");
        write_skill(
            &bi,
            "only-builtin",
            "---\ndescription: 只有 builtin\n---\nB",
        );
        let mut cfg = SkillsCfg::new(ws.to_string_lossy());
        cfg.builtin = bi.to_string_lossy().to_string();
        let set = SkillSet::load(&cfg);
        assert_eq!(set.get("shared").unwrap().source, SkillSource::Workspace);
        assert!(set.get("shared").unwrap().instructions.contains("WS"));
        let b = set.get("only-builtin").unwrap();
        assert_eq!(b.source, SkillSource::Builtin);
        assert!(set.render_list().contains("（builtin，"));
    }

    #[test]
    fn disabled_names_are_skipped() {
        let root = tmp_root("skills-dis");
        write_skill(&root, "a", SAMPLE);
        write_skill(&root, "b", ALWAYS);
        let mut cfg = SkillsCfg::new(root.to_string_lossy());
        cfg.disabled = vec!["a".into()];
        let set = SkillSet::load(&cfg);
        assert_eq!(set.names(), vec!["b"]);
    }

    #[test]
    fn rescan_sees_new_skill_without_restart() {
        let root = tmp_root("skills-hot");
        let cfg = SkillsCfg::new(root.to_string_lossy());
        assert_eq!(SkillSet::load(&cfg).len(), 0);
        write_skill(&root, "later", SAMPLE);
        assert_eq!(SkillSet::load(&cfg).len(), 1, "每轮重新扫描 = 热生效");
    }

    #[test]
    fn explicit_dollar_reference_loads_that_skill_only() {
        let root = tmp_root("skills-explicit");
        write_skill(&root, "daily-report", SAMPLE);
        write_skill(&root, "tone", ALWAYS);
        let set = SkillSet::load(&SkillsCfg::new(root.to_string_lossy()));
        let names = explicit_names("帮我 $daily-report 一下，别理 $nope", &set);
        assert_eq!(names, vec!["daily-report"]);
        let block = explicit_block(&set, &names, true).unwrap();
        assert!(block.contains("召回今日记忆"));
        assert!(block.starts_with("[Active Skills — 本轮显式调用"));
        // always 技能已常驻，显式调用不重复注入
        let tone = explicit_names("$tone", &set);
        assert_eq!(tone, vec!["tone"]);
        assert!(explicit_block(&set, &tone, true).is_none());
    }

    #[test]
    fn save_skill_io_failure_is_io_error_not_param_error() {
        // root 指向一个普通文件 → create_dir_all 必失败；必须保留为 AppError::Io，
        // 否则 normalize_tool_error 会把它误标成 E_PARAM。
        let root = tmp_root("skills-io-fail");
        std::fs::create_dir_all(&root).unwrap();
        let fake_root = root.join("not-a-dir");
        std::fs::write(&fake_root, "i am a file").unwrap();
        let err = save_skill(
            &fake_root.to_string_lossy(),
            "my-skill",
            "描述",
            "正文",
            false,
        )
        .unwrap_err();
        assert!(
            matches!(err, AppError::Io(_)),
            "IO 失败必须是 AppError::Io，得到 {err:?}"
        );
    }

    #[test]
    fn save_skill_writes_directory_and_is_idempotent() {
        let root = tmp_root("skills-save");
        let path = save_skill(
            &root.to_string_lossy(),
            "my-skill",
            "描述",
            "第一步\n第二步",
            false,
        )
        .unwrap();
        assert!(path.ends_with(Path::new("my-skill").join(SKILL_FILE)));
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.starts_with("---\nname: my-skill"));
        assert!(text.contains("第二步"));
        // 再存一次覆盖不报错，且目录不重复
        save_skill(
            &root.to_string_lossy(),
            "my-skill",
            "新描述",
            "新正文",
            true,
        )
        .unwrap();
        let set = SkillSet::load(&SkillsCfg::new(root.to_string_lossy()));
        assert_eq!(set.len(), 1);
        assert!(set.get("my-skill").unwrap().always);
        assert!(set.get("my-skill").unwrap().instructions.contains("新正文"));
    }

    #[test]
    fn sanitize_name_rejects_traversal_and_empty() {
        assert_eq!(sanitize_name("../etc").as_deref(), Some("etc"));
        assert_eq!(sanitize_name("$Good_1-x").as_deref(), Some("Good_1-x"));
        assert!(sanitize_name("   ").is_none());
        assert!(sanitize_name(&"a".repeat(65)).is_none());
    }

    #[test]
    fn parse_errors_are_reported_not_panicked() {
        assert!(parse_skill("没有围栏", "x").is_err());
        assert!(parse_skill("---\ndescription: d\n", "x").is_err());
        let ok = parse_skill("---\n---\n正文", "x").unwrap();
        assert_eq!(ok.name, "x", "name 缺省取目录名");
    }
}
