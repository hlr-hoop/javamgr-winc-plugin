//! 项目注册数据的持久化：`projects.json`，原子写，损坏时丢弃重建。

use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// 一个被纳管的 jar 项目。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Project {
    /// 项目标识（随机短 id，进程与日志都按它关联）。
    pub id: String,
    /// 显示名称，默认取 jar 文件名去扩展名。
    pub name: String,
    /// jar 的绝对路径。
    pub jar: PathBuf,
    /// 绑定的 JDK home，为空时用 `JAVA_HOME` 或 `PATH` 上的 `java`。
    #[serde(default)]
    pub jdk: String,
    /// JVM 参数（`-Xmx512m -Dfoo=bar`），拼在 `-jar` 之前。
    #[serde(default)]
    pub jvm_args: String,
    /// Maven 构建参数（如 `clean package -DskipTests`）。
    #[serde(default)]
    pub build_args: String,
    /// 传给 `java -jar` 之后的程序参数。
    #[serde(default)]
    pub program_args: String,
}

impl Project {
    /// 返回 jar 所在目录，子进程的工作目录（复刻「cd 到目录再启动」）。
    pub fn work_dir(&self) -> PathBuf {
        self.jar
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."))
    }
}

/// 数据目录：macOS 在 `~/Library/Application Support`，Windows 在 `%APPDATA%`，
/// 其余按 `XDG_DATA_HOME` 或 `~/.local/share`。
pub fn data_dir() -> PathBuf {
    let base = if cfg!(target_os = "macos") {
        std::env::var("HOME")
            .map(|home| PathBuf::from(home).join("Library/Application Support"))
            .unwrap_or_else(|_| PathBuf::from("."))
    } else if cfg!(target_os = "windows") {
        std::env::var("APPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(|_| PathBuf::from("."))
    } else {
        std::env::var("XDG_DATA_HOME")
            .map(PathBuf::from)
            .or_else(|_| {
                std::env::var("HOME")
                    .map(|home| PathBuf::from(home).join(".local/share"))
            })
            .unwrap_or_else(|_| PathBuf::from("."))
    };
    base.join("winc-javamgr")
}

/// 存储句柄：数据目录下的 `projects.json`。
pub struct Store {
    path: PathBuf,
}

impl Store {
    /// 以默认数据目录建存储，目录不存在时创建。
    pub fn open() -> std::io::Result<Self> {
        let dir = data_dir();
        fs::create_dir_all(&dir)?;
        Ok(Self {
            path: dir.join("projects.json"),
        })
    }

    /// 以指定路径建存储（自定义数据目录与测试用）。
    pub(crate) fn with_path(path: PathBuf) -> Self {
        Self { path }
    }

    /// 存储文件所在的数据目录。
    pub fn dir(&self) -> PathBuf {
        self.path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(data_dir)
    }

    /// 读出全部项目；文件缺失时返回空列表，损坏时把原文件备份为
    /// `projects.json.corrupt` 后返回 `Err`（避免静默清空后被写操作覆盖丢数据）。
    pub fn load_checked(&self) -> Result<Vec<Project>, String> {
        let text = match fs::read_to_string(&self.path) {
            Ok(text) => text,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(err) => {
                return Err(format!(
                    "读取 {} 失败：{err}",
                    self.path.display()
                ));
            }
        };
        serde_json::from_str(&text).map_err(|err| {
            let backup = backup_corrupt(&self.path);
            match backup {
                Some(path) => format!(
                    "projects.json 数据损坏：{err}（原文件已备份为 {}；修复或恢复后再操作）",
                    path.display()
                ),
                None => format!(
                    "projects.json 数据损坏：{err}（备份原文件失败，请手动检查 {}）",
                    self.path.display()
                ),
            }
        })
    }

    /// 读出全部项目；兼容旧调用：文件缺失或损坏时返回空列表（内部告警到 stderr）。
    pub fn load(&self) -> Vec<Project> {
        match self.load_checked() {
            Ok(projects) => projects,
            Err(err) => {
                eprintln!("javamgr: {err}");
                Vec::new()
            }
        }
    }

    /// 原子保存：先写临时文件，再替换目标。
    pub fn save(&self, projects: &[Project]) -> std::io::Result<()> {
        let text = serde_json::to_string_pretty(projects).expect("projects serialize");
        let tmp = self.path.with_extension("json.tmp");
        fs::write(&tmp, text.as_bytes())?;
        fs::rename(&tmp, &self.path)
    }

    /// 日志目录（数据目录下的 `logs`），不存在时创建。
    pub fn logs_dir(&self) -> std::io::Result<PathBuf> {
        let dir = self.path.parent().unwrap_or(&data_dir()).join("logs");
        fs::create_dir_all(&dir)?;
        Ok(dir)
    }
}

/// 把损坏的数据文件备份为 `<文件名>.corrupt`（已存在时不覆盖首次备份）。
pub(crate) fn backup_corrupt(path: &Path) -> Option<PathBuf> {
    let name = path.file_name()?.to_string_lossy();
    let backup = path.with_file_name(format!("{name}.corrupt"));
    if !backup.exists() {
        fs::copy(path, &backup).ok()?;
    }
    Some(backup)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 保存后读回字段一致，是原子替换（不留临时文件）。
    #[test]
    fn roundtrip() {
        let dir = std::env::temp_dir().join(format!("winc-javamgr-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = Store {
            path: dir.join("projects.json"),
        };
        let projects = vec![Project {
            id: "abc123".into(),
            name: "demo".into(),
            jar: PathBuf::from("/tmp/demo.jar"),
            jdk: "/Library/Java/JavaVirtualMachines/jdk-17".into(),
            build_args: "clean package -DskipTests".into(),
            jvm_args: "-Xmx512m".into(),
            program_args: "--port 8080".into(),
        }];
        store.save(&projects).unwrap();
        let loaded = store.load();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].name, "demo");
        assert_eq!(loaded[0].program_args, "--port 8080");
        assert!(!dir.join("projects.json.tmp").exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// 损坏文件按空列表处理，不 panic。
    #[test]
    fn corrupted_file_is_empty() {
        let dir = std::env::temp_dir().join(format!("winc-javamgr-bad-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = Store {
            path: dir.join("projects.json"),
        };
        std::fs::write(&store.path, b"{ not json").unwrap();
        assert!(store.load().is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// 工作目录取 jar 的父目录。
    #[test]
    fn work_dir_is_jar_parent() {
        let project = Project {
            id: "x".into(),
            name: "x".into(),
            jar: PathBuf::from("/srv/app/demo.jar"),
            jdk: String::new(),
            build_args: String::new(),
            jvm_args: String::new(),
            program_args: String::new(),
        };
        assert_eq!(project.work_dir(), PathBuf::from("/srv/app"));
    }
}
