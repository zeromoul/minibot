//! 测试专用临时文件助手（仅 `cfg(test)` 编译，不进产物）。
//! tag 区分用途；pid + 全局递增 seq 防同毫秒同路径冲突（根治 DatabaseBusy 类偶发）。
#![cfg(test)]

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

static SEQ: AtomicU64 = AtomicU64::new(0);

/// 唯一临时路径（目录或文件基名）。调用方决定是否加扩展名。
pub fn tmp_path(tag: &str) -> PathBuf {
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!("minibot-{tag}-{}-{seq}", std::process::id()))
}

/// 唯一临时目录。
pub fn tmp_dir(tag: &str) -> PathBuf {
    tmp_path(tag)
}

/// 唯一临时 SQLite 数据库（已打开，WAL）。
pub fn tmp_db(tag: &str) -> (PathBuf, Arc<crate::store::db::Db>) {
    let p = tmp_path(tag).with_extension("db");
    (p.clone(), Arc::new(crate::store::db::open(&p).unwrap()))
}
