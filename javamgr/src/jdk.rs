//! JDK 扫描：标准安装位置 + `JAVA_HOME` + `PATH`，读各 JDK 的 `release` 文件取版本。

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

/// 一个发现的 JDK。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Jdk {
    /// JDK home 目录。
    pub home: PathBuf,
    /// 版本号（如 `17.0.12`），未知时为空。
    pub version: String,
}

impl Jdk {
    /// 展示名：`17.0.12 — /path/to/home`。
    pub fn label(&self) -> String {
        if self.version.is_empty() {
            self.home.display().to_string()
        } else {
            format!("{} — {}", self.version, self.home.display())
        }
    }
}

/// 扫描本机的 JDK，按 home 去重排序。
pub fn scan() -> Vec<Jdk> {
    let mut found: BTreeMap<PathBuf, Jdk> = BTreeMap::new();
    for home in candidate_homes() {
        if let Some(jdk) = inspect(&home) {
            found.insert(jdk.home.clone(), jdk);
        }
    }
    found.into_values().collect()
}

/// 返回候选的 JDK home 目录。
fn candidate_homes() -> Vec<PathBuf> {
    let mut homes = Vec::new();
    if let Ok(java_home) = std::env::var("JAVA_HOME") {
        if !java_home.trim().is_empty() {
            homes.push(PathBuf::from(java_home));
        }
    }
    for root in install_roots() {
        let Ok(entries) = fs::read_dir(&root) else {
            continue;
        };
        for entry in entries.flatten() {
            let home = jdk_home_under(&entry.path());
            if home.is_some() {
                homes.extend(home);
            }
        }
    }
    homes
}

/// 各平台的常见安装根目录。
fn install_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if cfg!(target_os = "macos") {
        roots.push(PathBuf::from("/Library/Java/JavaVirtualMachines"));
        if let Ok(home) = std::env::var("HOME") {
            roots.push(PathBuf::from(home).join("Library/Java/JavaVirtualMachines"));
        }
    } else if cfg!(target_os = "windows") {
        for base in ["C:\\Program Files\\Java", "C:\\Program Files\\Eclipse Adoptium", "C:\\Program Files\\Microsoft"] {
            roots.push(PathBuf::from(base));
        }
    } else {
        roots.push(PathBuf::from("/usr/lib/jvm"));
    }
    roots
}

/// 目录 `path` 下 JDK home 的位置：Windows/Linux 直接是子目录；macOS 还要下探 `Contents/Home`。
fn jdk_home_under(path: &Path) -> Option<PathBuf> {
    if !path.is_dir() {
        return None;
    }
    if cfg!(target_os = "macos") && path.join("Contents/Home/bin/java").exists() {
        return Some(path.join("Contents/Home"));
    }
    if path.join("bin/java").exists() || path.join("bin/java.exe").exists() {
        return Some(path.to_path_buf());
    }
    None
}

/// 检查 `home` 是不是可用 JDK，读 `release` 文件取版本。
fn inspect(home: &Path) -> Option<Jdk> {
    let java = if cfg!(target_os = "windows") {
        home.join("bin/java.exe")
    } else {
        home.join("bin/java")
    };
    if !java.exists() {
        return None;
    }
    let version = read_release_version(home)
        .or_else(|| version_from_command(&java))
        .unwrap_or_default();
    Some(Jdk {
        home: home.to_path_buf(),
        version,
    })
}

/// 读 `<home>/release` 中的 `JAVA_VERSION="17.0.12"` 行。
fn read_release_version(home: &Path) -> Option<String> {
    let text = fs::read_to_string(home.join("release")).ok()?;
    for line in text.lines() {
        if let Some(value) = line.strip_prefix("JAVA_VERSION=") {
            return Some(value.trim_matches('"').to_owned());
        }
    }
    None
}

/// `release` 文件缺失时运行 `java -version` 解析 stderr 首行。
fn version_from_command(java: &Path) -> Option<String> {
    let output = Command::new(java).arg("-version").output().ok()?;
    let text = String::from_utf8_lossy(&output.stderr);
    let line = text.lines().next()?;
    let start = line.find('"')? + 1;
    let rest = &line[start..];
    let end = rest.find('"')?;
    Some(rest[..end].to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 从 release 文件解析版本号。
    #[test]
    fn parses_release_version() {
        let dir = std::env::temp_dir().join(format!("winc-jdk-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("release"),
            b"IMPLEMENTOR=\"Eclipse Adoptium\"\nJAVA_VERSION=\"17.0.12\"\n",
        )
        .unwrap();
        assert_eq!(
            read_release_version(&dir).as_deref(),
            Some("17.0.12")
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// release 缺失且 java 不存在时，inspect 返回 None（不算 JDK）。
    #[test]
    fn rejects_missing_java() {
        let dir = std::env::temp_dir().join(format!("winc-jdk-empty-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        assert!(inspect(&dir).is_none());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// 展示名：有版本带版本，无版本只给路径。
    #[test]
    fn labels() {
        let jdk = Jdk {
            home: PathBuf::from("/jvm/17"),
            version: "17.0.12".into(),
        };
        assert_eq!(jdk.label(), "17.0.12 — /jvm/17");
        let plain = Jdk {
            home: PathBuf::from("/jvm/x"),
            version: String::new(),
        };
        assert_eq!(plain.label(), "/jvm/x");
    }
}
