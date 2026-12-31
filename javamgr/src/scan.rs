//! 递归收集目录下的 jar：跳过隐藏目录，按上限截断，路径规范化去重。

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

/// 递归收集 `directory` 下的 jar（跳过 `.` 开头的目录与文件），最多 `limit` 个，
/// 返回规范化后的绝对路径（升序、去重）。目录不可读时返回已收集的部分。
pub fn jars_under(directory: &Path, limit: usize) -> Vec<PathBuf> {
    let mut found = BTreeSet::new();
    walk(directory, limit, &mut found, 0);
    found.into_iter().collect()
}

fn walk(dir: &Path, limit: usize, found: &mut BTreeSet<PathBuf>, depth: usize) {
    if found.len() >= limit || depth > 8 {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') {
            continue;
        }
        if path.is_dir() {
            walk(&path, limit, found, depth + 1);
        } else if name.to_lowercase().ends_with(".jar") {
            let canonical = path.canonicalize().unwrap_or(path);
            found.insert(canonical);
            if found.len() >= limit {
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 收集嵌套目录的 jar，跳过隐藏目录，规范化去重。
    #[test]
    fn collects_nested_jars() {
        let base = std::env::temp_dir().join(format!("winc-scan-test-{}", std::process::id()));
        let deep = base.join("a/b/target");
        std::fs::create_dir_all(&deep).unwrap();
        let hidden = base.join(".git");
        std::fs::create_dir_all(&hidden).unwrap();
        for path in [
            base.join("top.jar"),
            deep.join("nested.jar"),
            hidden.join("skipped.jar"),
            base.join("not-a-jar.txt"),
        ] {
            std::fs::write(&path, b"x").unwrap();
        }
        let jars = jars_under(&base, 500);
        let names: Vec<String> = jars
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec!["nested.jar", "top.jar"], "升序且跳过隐藏目录");
        assert!(jars.iter().all(|p| p.is_absolute()), "路径已规范化");
        std::fs::remove_dir_all(&base).unwrap();
    }

    /// 上限截断：超过 limit 时停止收集。
    #[test]
    fn respects_limit() {
        let base = std::env::temp_dir().join(format!("winc-scan-limit-{}", std::process::id()));
        std::fs::create_dir_all(&base).unwrap();
        for i in 0..5 {
            std::fs::write(base.join(format!("j{i}.jar")), b"x").unwrap();
        }
        assert_eq!(jars_under(&base, 3).len(), 3);
        std::fs::remove_dir_all(&base).unwrap();
    }

    /// 目录不存在时返回空。
    #[test]
    fn missing_dir_is_empty() {
        assert!(jars_under(Path::new("/nonexistent/winc-scan"), 10).is_empty());
    }
}
