//! 文件工具：read_file / write_file / edit_file / list_dir。
//!
//! 安全模型：所有路径参数都会被约束在「允许目录」内（config `[guard] shell_allow_dirs`，
//! 未配置时退化为进程当前目录）。解析顺序：相对路径先拼到 root；绝对路径直接用；
//! 随后对已存在的最深祖先做 canonicalize，再前缀校验（`..` 穿越被直接拒）。
//! edit_file 每次修改前写 `<file>.bak` 备份，可回滚。
//!
//! 本文件只提供纯逻辑 async 函数；注册（ToolDef + 包装成 Tool）统一在
//! `tools/builtin.rs` 的 `register_all` 里用 `tool!` 宏一行完成。

use serde_json::{Value, json};
use std::path::{Path, PathBuf};

use crate::error::{AppError, AppResult};

pub const READ_DEFAULT_LIMIT: u64 = 200;
pub const READ_MAX_LIMIT: u64 = 1000;
pub const LIST_MAX_ENTRIES: usize = 500;

/// 允许的文件根目录列表（第一个是默认 cwd）。
#[derive(Debug, Clone)]
pub struct FsRoots {
    pub roots: Vec<PathBuf>,
    /// 精确文件授权：只放行这些文件本身，绝不升级为其所在目录。
    pub files: Vec<PathBuf>,
}

impl FsRoots {
    pub fn from_dirs(dirs: Vec<PathBuf>) -> Self {
        Self::from_policy(dirs, Vec::new())
    }

    /// 目录根 + 精确文件白名单（精确文件不会变成目录授权）。
    pub fn from_policy(dirs: Vec<PathBuf>, files: Vec<PathBuf>) -> Self {
        let mut roots = dirs;
        if roots.is_empty() {
            roots.push(std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
        }
        Self { roots, files }
    }

    /// 路径比较键：Windows 大小写不敏感（等价 nanobot 的 os.path.normcase）。
    fn path_key(p: &Path) -> String {
        let s = p.to_string_lossy().to_string();
        if cfg!(windows) { s.to_lowercase() } else { s }
    }

    /// 是否命中精确文件授权。与 nanobot 同款条款：目录不算、子路径不算。
    fn exact_file_allowed(&self, canonical: &Path) -> bool {
        if self.files.is_empty() || canonical.is_dir() {
            return false;
        }
        let key = Self::path_key(canonical);
        self.files.iter().any(|f| {
            f.canonicalize()
                .map(|c| Self::path_key(&c) == key)
                .unwrap_or(false)
        })
    }

    fn primary(&self) -> &Path {
        &self.roots[0]
    }

    /// 解析公共段：相对路径拼 root → 对最深存在祖先 canonicalize。
    /// 返回 (canonical 基座, 尚不存在的尾部组件)。
    fn resolve_base(&self, raw: &str) -> AppResult<(PathBuf, Vec<std::ffi::OsString>)> {
        let raw = raw.trim();
        if raw.is_empty() {
            return Err(AppError::ParamError("path 不能为空".into()));
        }
        let p = Path::new(raw);
        let joined = if p.is_absolute() {
            p.to_path_buf()
        } else {
            self.primary().join(p)
        };
        let mut probe = joined.clone();
        let mut need_create = Vec::new();
        while !probe.exists() {
            match probe.parent() {
                Some(parent) => {
                    need_create.push(probe.file_name().unwrap_or_default().to_os_string());
                    probe = parent.to_path_buf();
                }
                None => break,
            }
        }
        let canonical = probe
            .canonicalize()
            .map_err(|e| AppError::ParamError(format!("路径不可解析 {joined:?}: {e}")))?;
        Ok((canonical, need_create))
    }

    fn rejoin(canonical: PathBuf, need_create: Vec<std::ffi::OsString>) -> PathBuf {
        let mut out = canonical;
        for part in need_create.into_iter().rev() {
            out.push(part);
        }
        out
    }

    /// 校验并解析用户给的路径到允许目录内；不存在时对最深存在祖先做前缀校验。
    /// 越界返回 `GuardDeny`（文案含「路径越界」，调用方可识别并走 file_access 放行通道）。
    pub fn resolve(&self, raw: &str) -> AppResult<PathBuf> {
        let (canonical, need_create) = self.resolve_base(raw)?;
        let in_root = self.roots.iter().any(|r| {
            r.canonicalize()
                .map(|cr| canonical.starts_with(&cr))
                .unwrap_or(false)
        });
        // 精确文件授权只对「路径本身」生效：只要还需要新建尾部组件
        // （说明目标是某个尚不存在的子路径），就不能靠祖先文件的授权放行。
        let exact = need_create.is_empty() && self.exact_file_allowed(&canonical);
        if !in_root && !exact {
            return Err(AppError::GuardDeny(format!(
                "路径越界（不在允许目录/文件清单内）: {}",
                raw.trim()
            )));
        }
        Ok(Self::rejoin(canonical, need_create))
    }

    /// 越界放行通道：`file_access` 授权命中后由工具层调用——解析语义与
    /// `resolve` 一致（相对路径拼 root、canonicalize、拼回待建尾部），但不做边界校验。
    pub fn resolve_unrestricted(&self, raw: &str) -> AppResult<PathBuf> {
        let (canonical, need_create) = self.resolve_base(raw)?;
        Ok(Self::rejoin(canonical, need_create))
    }
}

// ── 纯函数（单测覆盖）───────────────────────────────────────────────────────

/// 行号渲染：offset 为 1 起始行号；越界时返回空内容。
pub fn render_read(content: &str, offset: u64, limit: u64) -> Value {
    let total = content.lines().count() as u64;
    // offset 越过文件末尾 → 空结果（明确语义，不回退到最后一行）
    if total == 0 || offset > total {
        return json!({
            "total_lines": total,
            "offset": offset,
            "lines_returned": 0,
            "truncated": false,
            "content": "",
        });
    }
    let start = offset.max(1).min(total);
    let end = (start + limit - 1).min(total);
    let body: Vec<String> = content
        .lines()
        .skip((start - 1) as usize)
        .take(limit as usize)
        .enumerate()
        .map(|(i, l)| format!("{}: {l}", start + i as u64))
        .collect();
    json!({
        "total_lines": total,
        "offset": start,
        "lines_returned": body.len(),
        "truncated": end < total,
        "content": body.join("\n"),
    })
}

/// 替换 old_string；replace_all=false 时必须恰好命中一次。
/// 返回 (新文本, 替换次数)。
pub fn apply_edit(
    text: &str,
    old: &str,
    new: &str,
    replace_all: bool,
) -> Result<(String, usize), String> {
    if old.is_empty() {
        return Err("old_string 不能为空".into());
    }
    let count = text.matches(old).count();
    if count == 0 {
        return Err("old_string 在文件中不存在".into());
    }
    if !replace_all && count > 1 {
        return Err(format!(
            "old_string 命中 {count} 处，请扩大上下文使其唯一，或 replace_all=true"
        ));
    }
    Ok((
        if replace_all {
            text.replace(old, new)
        } else {
            text.replacen(old, new, 1)
        },
        count,
    ))
}

// ── 工具实现（纯 async 函数，由 builtin.rs 用 tool! 宏包装注册）─────────────

use crate::store::db::Db;
use std::sync::Arc;

/// 「file_access」授权命中 → list_dir/read_file/write_file/edit_file 可越过
/// allow_dirs 访问任意路径。授权入口：用户回复 `grant file_access`；
/// 撤销：`revoke file_access` / `revoke all`。conv/user 由 runtime 注入 args。
fn escalation_allowed(db: Option<&Arc<Db>>, args: &Value) -> bool {
    let Some(db) = db else { return false };
    let conv = args.get("conv_id").and_then(Value::as_str).unwrap_or("");
    let user = args.get("user_id").and_then(Value::as_str).unwrap_or("");
    if conv.is_empty() || user.is_empty() {
        return false;
    }
    crate::confirm::ConfirmGrants::new(db.clone()).is_granted(conv, user, "file_access")
}

const ESCALATION_HINT: &str = "\n越界放行方式：让用户回复 `grant file_access`（永久授权，list_dir/read_file/write_file/edit_file 此后可访问任意路径），或把目录加入 [guard] shell_allow_dirs。";

/// 工具层的路径解析：边界内直接放行；越界时若 `file_access` 已授权则放行，
/// 否则拒绝并附放行指引。
fn escalate_or_err(
    roots: &FsRoots,
    db: Option<&Arc<Db>>,
    args: &Value,
    raw: &str,
) -> AppResult<PathBuf> {
    match roots.resolve(raw) {
        Ok(p) => Ok(p),
        Err(AppError::GuardDeny(m)) if m.contains("路径越界") => {
            if escalation_allowed(db, args) {
                roots.resolve_unrestricted(raw)
            } else {
                Err(AppError::GuardDeny(format!("{m}{ESCALATION_HINT}")))
            }
        }
        Err(e) => Err(e),
    }
}

/// 读文件片段：{path, offset?(1-based 行), limit?(默认200,上限1000)}
pub async fn read_file(roots: &FsRoots, db: Option<&Arc<Db>>, args: Value) -> AppResult<Value> {
    let path = args
        .get("path")
        .and_then(Value::as_str)
        .ok_or_else(|| AppError::ParamError("缺少 path".into()))?;
    let p = escalate_or_err(roots, db, &args, path)?;
    let content = std::fs::read_to_string(&p)
        .map_err(|e| AppError::ParamError(format!("读取失败 {p:?}: {e}")))?;
    let offset = args.get("offset").and_then(Value::as_u64).unwrap_or(1);
    let limit = args
        .get("limit")
        .and_then(Value::as_u64)
        .unwrap_or(READ_DEFAULT_LIMIT)
        .clamp(1, READ_MAX_LIMIT);
    let mut out = render_read(&content, offset, limit);
    if let Value::Object(m) = &mut out {
        m.insert("path".into(), json!(p.display().to_string()));
    }
    Ok(out)
}

/// 写文件：{path, content, overwrite?(默认false)}；已存在且未 overwrite 拒绝。
pub async fn write_file(roots: &FsRoots, db: Option<&Arc<Db>>, args: Value) -> AppResult<Value> {
    let path = args
        .get("path")
        .and_then(Value::as_str)
        .ok_or_else(|| AppError::ParamError("缺少 path".into()))?;
    let content = args
        .get("content")
        .and_then(Value::as_str)
        .ok_or_else(|| AppError::ParamError("缺少 content".into()))?;
    let overwrite = args
        .get("overwrite")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let p = escalate_or_err(roots, db, &args, path)?;
    if p.exists() && !overwrite {
        return Err(AppError::ParamError(format!(
            "文件已存在 {}: 传 overwrite=true 才能覆盖",
            p.display()
        )));
    }
    if let Some(dir) = p.parent() {
        std::fs::create_dir_all(dir)
            .map_err(|e| AppError::ParamError(format!("建目录失败 {dir:?}: {e}")))?;
    }
    let bytes = content.len();
    std::fs::write(&p, content)
        .map_err(|e| AppError::ParamError(format!("写入失败 {p:?}: {e}")))?;
    Ok(json!({
        "path": p.display().to_string(),
        "bytes": bytes,
        "overwritten": p.exists(),
        "ok": true,
    }))
}

/// 编辑文件：{path, old_string, new_string, replace_all?(默认false)}；先写 .bak。
pub async fn edit_file(roots: &FsRoots, db: Option<&Arc<Db>>, args: Value) -> AppResult<Value> {
    let path = args
        .get("path")
        .and_then(Value::as_str)
        .ok_or_else(|| AppError::ParamError("缺少 path".into()))?;
    let old = args
        .get("old_string")
        .and_then(Value::as_str)
        .ok_or_else(|| AppError::ParamError("缺少 old_string".into()))?;
    let new = args.get("new_string").and_then(Value::as_str).unwrap_or("");
    let replace_all = args
        .get("replace_all")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let p = escalate_or_err(roots, db, &args, path)?;
    let text = std::fs::read_to_string(&p)
        .map_err(|e| AppError::ParamError(format!("读取失败 {p:?}: {e}")))?;
    let (updated, count) =
        apply_edit(&text, old, new, replace_all).map_err(AppError::ParamError)?;
    let bak = p.with_extension(format!(
        "{}bak",
        p.extension()
            .map(|e| format!("{}.", e.to_string_lossy()))
            .unwrap_or_default()
    ));
    std::fs::write(&bak, &text)
        .map_err(|e| AppError::ParamError(format!("备份失败 {bak:?}: {e}")))?;
    std::fs::write(&p, &updated)
        .map_err(|e| AppError::ParamError(format!("写回失败 {p:?}: {e}")))?;
    Ok(json!({
        "path": p.display().to_string(),
        "replacements": count,
        "backup": bak.display().to_string(),
        "ok": true,
    }))
}

/// 列目录：{path?(默认根目录)}；目录优先排序，上限 500 项。
pub async fn list_dir(roots: &FsRoots, db: Option<&Arc<Db>>, args: Value) -> AppResult<Value> {
    let raw = args.get("path").and_then(Value::as_str).unwrap_or(".");
    let p = escalate_or_err(roots, db, &args, raw)?;
    let entries = std::fs::read_dir(&p)
        .map_err(|e| AppError::ParamError(format!("列目录失败 {p:?}: {e}")))?;
    let mut items: Vec<Value> = Vec::new();
    for e in entries.flatten() {
        if items.len() >= LIST_MAX_ENTRIES {
            break;
        }
        let ft = e.file_type().ok();
        let meta = e.metadata().ok();
        items.push(json!({
            "name": e.file_name().to_string_lossy(),
            "type": if ft.is_some_and(|t| t.is_dir()) { "dir" } else { "file" },
            "size": meta.as_ref().map(|m| m.len()).unwrap_or(0),
            "modified_ms": meta.as_ref().and_then(|m| m.modified().ok())
                .map(|t| t.duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_millis() as u64).unwrap_or(0)),
        }));
    }
    items.sort_by(|a, b| {
        let ta = a["type"].as_str().unwrap_or("");
        let tb = b["type"].as_str().unwrap_or("");
        ta.cmp(tb).then_with(|| {
            a["name"]
                .as_str()
                .unwrap_or("")
                .cmp(b["name"].as_str().unwrap_or(""))
        })
    });
    Ok(json!({
        "path": p.display().to_string(),
        "count": items.len(),
        "truncated": items.len() >= LIST_MAX_ENTRIES,
        "entries": items,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// file_access 授权：四个文件工具可越过 allow_dirs；未授权仍拒绝。
    #[tokio::test]
    async fn file_access_grant_lets_file_tools_reach_any_path() {
        let dir = crate::testutil::tmp_dir("fsesc");
        std::fs::create_dir_all(&dir).unwrap();
        let root = dir.join("root");
        let outside = dir.join("outside");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let roots = FsRoots::from_dirs(vec![root]);
        let db = Arc::new(crate::store::db::open(&dir.join("t.db")).unwrap());
        let grants = crate::confirm::ConfirmGrants::new(db.clone());
        std::fs::write(outside.join("a.txt"), "hello").unwrap();
        let args = json!({
            "path": outside.join("a.txt").display().to_string(),
            "conv_id": "c2c:t",
            "user_id": "u",
        });
        // 未授权：越界拒绝，且文案带放行指引
        let err = read_file(&roots, Some(&db), args.clone())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("路径越界"), "{err}");
        assert!(err.to_string().contains("grant file_access"), "{err}");
        // 授权后：放行
        grants.grant("c2c:t", "u", "file_access");
        let v = read_file(&roots, Some(&db), args).await.unwrap();
        assert!(v.to_string().contains("1: hello"), "{v}");
        // 撤销后：再次拒绝
        grants.revoke("c2c:t", "u", "file_access");
        let args2 = json!({
            "path": outside.display().to_string(),
            "conv_id": "c2c:t",
            "user_id": "u",
        });
        assert!(list_dir(&roots, Some(&db), args2).await.is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_render_and_bounds() {
        let s = "a\nb\nc\nd";
        let out = render_read(s, 2, 2);
        assert_eq!(out["total_lines"], json!(4));
        assert_eq!(out["content"], json!("2: b\n3: c"));
        assert_eq!(out["truncated"], json!(true));
        // 越界 offset → 空结果
        let out2 = render_read(s, 99, 10);
        assert_eq!(out2["lines_returned"], json!(0));
        assert_eq!(out2["content"], json!(""));
        // limit 钳制到总数
        let out3 = render_read(s, 1, 100);
        assert_eq!(out3["lines_returned"], json!(4));
        assert_eq!(out3["truncated"], json!(false));
    }

    #[test]
    fn edit_uniqueness_rules() {
        let s = "foo bar foo";
        let (t, n) = apply_edit(s, "foo bar", "BAZ", false).unwrap();
        assert_eq!(t, "BAZ foo");
        assert_eq!(n, 1);
        // 多处命中且未 replace_all → 报错
        assert!(apply_edit(s, "foo", "x", false).is_err());
        // replace_all 全替换
        let (t2, n2) = apply_edit(s, "foo", "x", true).unwrap();
        assert_eq!(t2, "x bar x");
        assert_eq!(n2, 2);
        // 不存在
        assert!(apply_edit(s, "nope", "x", false).is_err());
        // 空 old
        assert!(apply_edit(s, "", "x", false).is_err());
    }

    #[test]
    fn resolve_confines_to_root() {
        let tmp = std::env::temp_dir().join(format!("minibot_fs_test_{}", std::process::id()));
        let inner = tmp.join("workspace");
        std::fs::create_dir_all(&inner).unwrap();
        let roots = FsRoots::from_dirs(vec![inner.clone()]);
        // 相对路径 → root 下
        let r = roots.resolve("a/b.txt").unwrap();
        assert!(r.starts_with(inner.canonicalize().unwrap()));
        // 越界绝对路径 → 拒绝
        let outside = tmp.join("outside.txt");
        std::fs::write(&outside, "x").unwrap();
        assert!(matches!(
            roots.resolve(outside.to_str().unwrap()),
            Err(AppError::GuardDeny(_))
        ));
        // `..` 穿越 → 拒绝
        let evil = inner.join("..").join("evil.txt");
        assert!(roots.resolve(evil.to_str().unwrap()).is_err());
        // 不存在但父目录在 root 内 → 通过（写文件前置校验）
        assert!(roots.resolve("newdir/new.txt").is_ok());
        std::fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn exact_file_grant_allows_file_but_not_children_or_directory() {
        let tmp = crate::testutil::tmp_dir("fs-exact");
        std::fs::create_dir_all(&tmp).unwrap();
        let root = tmp.join("root");
        std::fs::create_dir_all(&root).unwrap();
        let secret = tmp.join("secret.txt");
        std::fs::write(&secret, "sv").unwrap();

        // 只授精确文件，root 内路径照旧放行
        let roots = FsRoots::from_policy(vec![root.clone()], vec![secret.clone()]);
        assert!(roots.resolve(secret.to_str().unwrap()).is_ok());
        assert!(roots.resolve(root.join("a.txt").to_str().unwrap()).is_ok());

        // 精确文件授权不得升级成目录：子路径必须被拒
        let child = secret.join("child.txt");
        let err = roots.resolve(child.to_str().unwrap()).unwrap_err();
        assert!(
            matches!(err, AppError::GuardDeny(ref m) if m.contains("路径越界")),
            "{err}"
        );

        // 同名路径变成目录后也不再放行（不因 is_dir 而放宽）
        std::fs::remove_file(&secret).unwrap();
        std::fs::create_dir_all(&secret).unwrap();
        let err = roots.resolve(secret.to_str().unwrap()).unwrap_err();
        assert!(matches!(err, AppError::GuardDeny(_)), "{err}");
        std::fs::remove_dir_all(&tmp).ok();
    }
}
