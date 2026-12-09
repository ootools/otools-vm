//! Legacy → 统一数据空间的一次性整树迁移。
//!
//! 宿主给 native 插件注入 `pluginDataDir`：
//!   - legacy 空间：`~/.otools/local/<plugin-id>`
//!   - 统一空间：`~/.otools/spaces/<uuid>/plugins/<hash>`
//!
//! 当用户切到统一空间后，插件首次拿到新根时把 legacy 目录内容复制过去，
//! 让升级前存在本地的数据继续可用。设计要点：
//!   - 幂等：迁移完成后写 marker，后续启动直接跳过；
//!   - 不覆盖：目标已存在的文件保留，优先新空间数据；
//!   - 保留旧数据：legacy 目录不删除，可回滚；
//!   - 失败不影响主流程：所有 IO 错误都静默忽略。

use std::path::{Path, PathBuf};

const MARKER: &str = ".otools-legacy-migrated-v1";

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("OTOOLS_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
        })
        .or_else(|| {
            std::env::var_os("USERPROFILE")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
        })
}

fn normalize(plugin_id: &str) -> String {
    let s: String = plugin_id
        .trim()
        .to_lowercase()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if s.is_empty() {
        "unknown".into()
    } else {
        s
    }
}

/// legacy 数据根，对应 ot-storage 的 `tool_local_dir(plugin_id)`。
pub fn legacy_root(plugin_id: &str) -> Option<PathBuf> {
    home_dir().map(|h| h.join(".otools").join("local").join(normalize(plugin_id)))
}

fn copy_tree(src: &Path, dst: &Path) -> std::io::Result<()> {
    if !src.is_dir() {
        return Ok(());
    }
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let ty = entry.file_type()?;
        let target = dst.join(entry.file_name());
        if ty.is_dir() {
            copy_tree(&entry.path(), &target)?;
        } else if ty.is_file() && !target.exists() {
            std::fs::copy(entry.path(), &target)?;
        }
    }
    Ok(())
}

/// 若当前数据根是统一空间根，则把 legacy 数据整树复制过去。
/// 返回是否检测到并执行了（有旧数据的）迁移。
pub fn migrate(plugin_id: &str, new_root: &Path) -> bool {
    let Some(legacy) = legacy_root(plugin_id) else {
        return false;
    };
    let legacy_canon = std::fs::canonicalize(&legacy).unwrap_or_else(|_| legacy.clone());
    // 两边都 canonicalize 再比较：macOS 的 /var 是软链，字面量比较会把
    // legacy 空间误判成统一空间，导致自己复制自己并写入 marker。
    let new_canon = std::fs::canonicalize(new_root).unwrap_or_else(|_| new_root.to_path_buf());
    // 仍在 legacy 空间：数据就在当前位置，无需迁移。
    if new_canon == legacy_canon {
        return false;
    }
    let marker = new_root.join(MARKER);
    if marker.exists() {
        return false;
    }
    let had_data = legacy.is_dir();
    if had_data {
        let _ = copy_tree(&legacy, new_root);
    }
    let _ = std::fs::write(&marker, b"v1\n");
    had_data
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::Mutex;

    static ENV_LOCK: Mutex<()> = Mutex::new(());
    static SEQ: AtomicU32 = AtomicU32::new(0);

    fn with_home<T>(f: impl FnOnce(&Path) -> T) -> T {
        let guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let old = std::env::var_os("OTOOLS_HOME");
        let home = std::env::temp_dir().join(format!(
            "otools-vm-migrate-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).unwrap();
        std::env::set_var("OTOOLS_HOME", &home);
        let result = f(&home);
        match old {
            Some(v) => std::env::set_var("OTOOLS_HOME", v),
            None => std::env::remove_var("OTOOLS_HOME"),
        }
        drop(guard);
        let _ = std::fs::remove_dir_all(&home);
        result
    }

    #[test]
    fn copy_tree_skips_existing_and_recurses() {
        with_home(|home| {
            let src = home.join("src");
            let dst = home.join("dst");
            std::fs::create_dir_all(src.join("nested")).unwrap();
            std::fs::create_dir_all(&dst).unwrap();
            std::fs::write(src.join("a.json"), b"old-a").unwrap();
            std::fs::write(src.join("nested/b.json"), b"old-b").unwrap();
            std::fs::write(dst.join("a.json"), b"new-a").unwrap();

            super::copy_tree(&src, &dst).unwrap();

            assert_eq!(std::fs::read(dst.join("a.json")).unwrap(), b"new-a");
            assert_eq!(std::fs::read(dst.join("nested/b.json")).unwrap(), b"old-b");
        });
    }

    #[test]
    fn migrate_copies_legacy_once_and_is_idempotent() {
        with_home(|home| {
            let legacy = home.join(".otools/local/otools-vm");
            std::fs::create_dir_all(legacy.join("github")).unwrap();
            std::fs::write(legacy.join("releasehub.sqlite3"), b"legacy-db").unwrap();
            std::fs::write(legacy.join("github/connected.json"), b"{}").unwrap();
            let new_root = home.join("spaces/uuid/plugins/hash");

            assert!(super::migrate("otools-vm", &new_root));
            assert_eq!(
                std::fs::read(new_root.join("releasehub.sqlite3")).unwrap(),
                b"legacy-db"
            );
            assert!(new_root.join("github/connected.json").exists());
            assert!(new_root.join(MARKER).exists());

            // 修改 legacy 后再迁移：marker 存在则跳过，目标不被覆盖。
            std::fs::write(legacy.join("releasehub.sqlite3"), b"changed").unwrap();
            assert!(!super::migrate("otools-vm", &new_root));
            assert_eq!(
                std::fs::read(new_root.join("releasehub.sqlite3")).unwrap(),
                b"legacy-db"
            );
        });
    }

    #[test]
    fn migrate_noop_in_legacy_space() {
        with_home(|home| {
            let legacy = home.join(".otools/local/otools-vm");
            std::fs::create_dir_all(&legacy).unwrap();
            std::fs::write(legacy.join("releasehub.sqlite3"), b"db").unwrap();

            assert!(!super::migrate("otools-vm", &legacy));
            assert!(!legacy.join(MARKER).exists());
        });
    }
}
