//! 配置（config.json）：全局设置与仓库列表。

use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// 同步方式。默认提交模式：只推送用户自己提交的内容。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SyncMode {
    /// 只推送已提交内容；有未提交改动只提醒，不代劳。
    #[default]
    Commit,
    /// 自动把本地改动提交为一个同步提交并推送。
    Snapshot,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// 自动同步总开关（定时 + 开机）。
    pub auto_sync: bool,
    /// 定时同步间隔（分钟）。
    pub interval_minutes: u64,
    /// 登录（开机自启动）后先同步一遍。
    pub sync_on_login: bool,
    /// 退出/关机时提交并推送。
    pub push_on_exit: bool,
    /// 开机自启动（注册 HKCU Run 键；保存设置时应用）。
    pub autostart: bool,
    /// 首选编辑器 id（None = 自动检测）。
    pub editor: Option<String>,
    /// 界面语言。v1 仅 zh-CN。
    pub language: String,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            auto_sync: true,
            interval_minutes: 60,
            sync_on_login: true,
            push_on_exit: true,
            autostart: false,
            editor: None,
            language: "zh-CN".into(),
        }
    }
}

/// 定时同步间隔的取值范围（分钟）。
pub const MIN_INTERVAL: u64 = 1;
pub const MAX_INTERVAL: u64 = 1440;

impl Settings {
    /// 定时同步间隔换算成秒，夹在合法范围内。
    pub fn interval_secs(&self) -> u64 {
        self.interval_minutes.clamp(MIN_INTERVAL, MAX_INTERVAL) * 60
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RepoConfig {
    /// 仓库工作区路径，同时充当稳定 id。
    pub path: PathBuf,
    /// 显示别名（默认取文件夹名）。
    pub alias: Option<String>,
    pub mode: SyncMode,
    /// 本仓库参与自动同步。
    pub auto_sync: bool,
    pub sync_on_login: bool,
    pub push_on_exit: bool,
}

impl Default for RepoConfig {
    fn default() -> Self {
        Self {
            path: PathBuf::new(),
            alias: None,
            mode: SyncMode::Commit,
            auto_sync: true,
            sync_on_login: true,
            push_on_exit: true,
        }
    }
}

impl RepoConfig {
    pub fn id(&self) -> String {
        repo_id(&self.path)
    }

    pub fn display_name(&self) -> String {
        self.alias
            .clone()
            .or_else(|| {
                self.path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
            })
            .unwrap_or_else(|| self.path.to_string_lossy().into_owned())
    }
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub settings: Settings,
    pub repos: Vec<RepoConfig>,
}

impl Config {
    pub fn repo(&self, id: &str) -> Option<&RepoConfig> {
        self.repos.iter().find(|r| r.id() == *id)
    }

    pub fn contains_path(&self, path: &Path) -> bool {
        let id = repo_id(path);
        self.repos.iter().any(|r| r.id() == id)
    }
}

/// 仓库的稳定 id：绝对路径的规范化字符串（不依赖文件系统，路径不存在时也能用）。
pub fn repo_id(path: &Path) -> String {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(path)
    };
    normalize(&abs)
}

/// 词法规范化：解析 `.` `..`，统一分隔符为 `/`，保持盘符大小写。
fn normalize(path: &Path) -> String {
    let mut parts: Vec<String> = Vec::new();
    let mut prefix = String::new();
    for (i, comp) in path.components().enumerate() {
        match comp {
            std::path::Component::Prefix(p) => prefix = p.as_os_str().to_string_lossy().into_owned(),
            std::path::Component::RootDir => {
                if i == 1 {
                    prefix.push('\\');
                }
            }
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                parts.pop();
            }
            std::path::Component::Normal(c) => parts.push(c.to_string_lossy().into_owned()),
        }
    }
    let mut s = prefix;
    for p in &parts {
        if !s.ends_with('\\') && !s.ends_with('/') {
            s.push('\\');
        }
        s.push_str(p);
    }
    // 盘符不区分大小写。
    let mut chars = s.chars();
    if let Some(drive) = chars.next() {
        let rest: String = chars.collect();
        format!("{}{}", drive.to_ascii_lowercase(), rest)
    } else {
        s
    }
}

/// 配置、台账和日志所在的目录。
///
/// 默认是 `%LOCALAPPDATA%\GitSync`。设了环境变量 `GITSYNC_HOME` 就改用它，
/// 测试和排错时可以让程序用一套完全独立的配置运行，不影响日常用的那份。
pub fn config_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("GITSYNC_HOME") {
        if !dir.is_empty() {
            return PathBuf::from(dir);
        }
    }
    std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
        .join("GitSync")
}

/// 是否在用独立的配置目录（影响单实例的标识）。
pub fn custom_home() -> bool {
    std::env::var_os("GITSYNC_HOME").is_some_and(|dir| !dir.is_empty())
}

fn atomic_write(path: &Path, content: &str) -> std::io::Result<()> {
    let tmp = path.with_extension("json.tmp");
    fs::write(&tmp, content)?;
    // rename 覆盖已存在文件在 Windows 上要求目标可替换；先移除更稳。
    if path.exists() {
        let _ = fs::remove_file(path);
    }
    fs::rename(&tmp, path)
}

pub fn load(dir: &Path) -> Config {
    let path = dir.join("config.json");
    match fs::read_to_string(&path) {
        Ok(text) => match serde_json::from_str(&text) {
            Ok(cfg) => cfg,
            Err(e) => {
                crate::log::warn(&format!("config.json 解析失败，使用默认配置：{e}"));
                let _ = fs::rename(&path, dir.join("config.json.bak"));
                Config::default()
            }
        },
        Err(_) => Config::default(),
    }
}

pub fn save(dir: &Path, cfg: &Config) -> std::io::Result<()> {
    fs::create_dir_all(dir)?;
    let text = serde_json::to_string_pretty(cfg)?;
    atomic_write(&dir.join("config.json"), &text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repo_id_normalizes_case_of_drive_and_dotdot() {
        let a = repo_id(Path::new("D:\\Projects\\foo\\bar\\.."));
        let b = repo_id(Path::new("d:/Projects/foo"));
        assert_eq!(a, b);
    }

    #[test]
    fn roundtrip_serde() {
        let mut cfg = Config::default();
        cfg.repos.push(RepoConfig {
            path: PathBuf::from("D:\\Notes"),
            alias: Some("笔记".into()),
            mode: SyncMode::Snapshot,
            ..Default::default()
        });
        let text = serde_json::to_string(&cfg).unwrap();
        let back: Config = serde_json::from_str(&text).unwrap();
        assert_eq!(back, cfg);
    }

    #[test]
    fn defaults_survive_partial_json() {
        let cfg: Config = serde_json::from_str(r#"{"settings":{"interval_minutes":15}}"#).unwrap();
        assert_eq!(cfg.settings.interval_minutes, 15);
        assert!(cfg.settings.auto_sync);
        assert_eq!(cfg.settings.language, "zh-CN");
    }

    #[test]
    fn save_and_load_roundtrip_atomic() {
        let dir = std::env::temp_dir().join(format!("gitsync-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let mut cfg = Config::default();
        cfg.settings.interval_minutes = 30;
        save(&dir, &cfg).unwrap();
        let loaded = load(&dir);
        assert_eq!(loaded.settings.interval_minutes, 30);
        assert!(dir.join("config.json").exists());
        let _ = fs::remove_dir_all(&dir);
    }
}
