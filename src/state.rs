//! 台账（state.json）：每个仓库的同步状态。
//!
//! 正确性的来源：进程无论怎么退出（崩溃、断电、被关机强杀），
//! 下次启动都按台账补做未完成的同步。

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// 需要用户处理的问题。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Attention {
    /// 路径不存在。
    Missing,
    /// 不是 git 仓库。
    NotRepo,
    /// 找不到 git.exe。
    NoGit,
    /// index.lock 被占用（IDE 的 git 正在操作）。
    Locked,
    /// 有一次未完成的变基，需要先处理。
    Rebase,
    /// 缺少 user.name / user.email（快照模式无法提交）。
    NoIdentity,
    /// 远程没有对应分支，且提交模式不代建。
    NoUpstream,
    /// 认证失败（需要重新登录凭据）。
    Auth,
    /// 网络不通。
    Offline,
    /// git 命令超时。
    Timeout,
    /// 安全检查拦截：敏感文件或超大文件。
    Safety { files: Vec<String> },
    /// 提交模式：有未提交改动，暂缓拉取。
    HeldDirty,
    /// 其他错误。
    Other { message: String },
}

/// 仓库当前状态。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Status {
    /// 与远程一致。
    #[default]
    Synced,
    /// 同步进行中，step 描述当前阶段。
    Syncing { step: String },
    /// 启动后正在检查本地状态（不联网）。
    Checking,
    /// 有本地提交未推送。
    Ahead { n: u32 },
    /// 落后远程。
    Behind { n: u32 },
    /// 同时领先和落后（会在下次同步时变基）。
    Diverged { ahead: u32, behind: u32 },
    /// 有未提交改动（提交模式）。
    Dirty,
    /// 拉取冲突，等待解决。
    Conflict { files: Vec<String> },
    /// 需要处理。
    Attention(Attention),
}

impl Status {
    /// 是否阻塞自动同步（需要用户介入的问题）。
    pub fn blocks_auto(&self) -> bool {
        match self {
            Status::Attention(a) => !a.transient(),
            Status::Conflict { .. } => true,
            _ => false,
        }
    }

    pub fn is_conflict(&self) -> bool {
        matches!(self, Status::Conflict { .. })
    }
}

impl Attention {
    /// 不用在这个工具里操作、可以按退避自动重试的问题。
    ///
    /// 「已暂缓拉取」也算：用户提交之后，下一次自动重试就自己恢复了。
    /// 要是让它挡住自动同步，仓库会悄悄退出时间表，看上去就像不再按间隔同步。
    pub fn transient(&self) -> bool {
        matches!(
            self,
            Attention::Locked
                | Attention::Auth
                | Attention::Offline
                | Attention::Timeout
                | Attention::HeldDirty
        )
    }

    /// 界面文案。
    pub fn text(&self) -> String {
        match self {
            Attention::Missing => "路径不存在".into(),
            Attention::NotRepo => "不是 git 仓库".into(),
            Attention::NoGit => "找不到 git.exe".into(),
            Attention::Locked => "git 被占用".into(),
            Attention::Rebase => "有未完成的变基".into(),
            Attention::NoIdentity => "缺少 git 提交身份".into(),
            Attention::NoUpstream => "远程没有对应分支".into(),
            Attention::Auth => "认证失败".into(),
            Attention::Offline => "网络不通".into(),
            Attention::Timeout => "操作超时".into(),
            Attention::Safety { files } => format!("安全拦截：{}", files.join("、")),
            Attention::HeldDirty => "有未提交改动，已暂缓拉取".into(),
            Attention::Other { message } => message.clone(),
        }
    }

    /// 需要用户动手处理时的一句话建议。
    pub fn hint(&self) -> Option<&'static str> {
        match self {
            Attention::Missing => Some("文件夹被移动或删除了，可以移除后重新添加"),
            Attention::NotRepo => Some("这个文件夹不是 git 仓库"),
            Attention::NoGit => Some("请安装 Git for Windows 后重启 GitSync"),
            Attention::Locked => Some("IDE 的 git 正在操作，稍后会自动重试"),
            Attention::Rebase => Some("请在编辑器里完成或放弃这次变基"),
            Attention::NoIdentity => Some("运行 git config --global user.name / user.email"),
            Attention::NoUpstream => Some("请先手动推送一次，或改用快照模式自动建立"),
            Attention::Auth => Some("点「立即同步」重新登录，或检查凭据/SSH 密钥"),
            Attention::Offline => Some("网络恢复后会自动重试"),
            Attention::Timeout => Some("稍后会自动重试"),
            Attention::Safety { .. } => Some("这些文件不会被自动提交，请自行处理"),
            Attention::HeldDirty => Some("先提交改动，或在快照模式下自动提交"),
            Attention::Other { .. } => None,
        }
    }
}

impl Status {
    /// 状态的短文案（列表上的徽章）。
    pub fn label(&self) -> String {
        match self {
            Status::Synced => "已同步".into(),
            Status::Checking => "正在检查…".into(),
            Status::Syncing { step } => step_label(step),
            Status::Ahead { n } => format!("↑{n} 未推送"),
            Status::Behind { n } => format!("↓{n} 待拉取"),
            Status::Diverged { ahead, behind } => format!("↑{ahead} ↓{behind} 待同步"),
            Status::Dirty => "有未提交改动".into(),
            Status::Conflict { files } => format!("冲突 {} 个文件", files.len()),
            Status::Attention(a) => a.text(),
        }
    }

    /// 是否处于进行中的状态。
    pub fn in_progress(&self) -> bool {
        matches!(self, Status::Syncing { .. } | Status::Checking)
    }
}

/// 把引擎内部的阶段名翻成界面上的一句话。
pub fn step_label(step: &str) -> String {
    match step {
        "排队" => "排队中…".into(),
        "检查" => "正在检查…".into(),
        "检查远程分支" => "正在检查远程…".into(),
        "获取远程" => "正在获取…".into(),
        "拉取远程" => "正在拉取…".into(),
        "提交快照" => "正在提交…".into(),
        "推送" => "正在推送…".into(),
        "完成变基" => "正在完成变基…".into(),
        "等待编辑器" => "等待编辑器…".into(),
        "放弃拉取" => "正在放弃…".into(),
        "切换分支" => "正在切换分支…".into(),
        "贮藏改动" => "正在贮藏…".into(),
        other => other.to_string(),
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RepoState {
    pub status: Status,
    pub branch: Option<String>,
    pub ahead: u32,
    pub behind: u32,
    pub dirty: bool,
    /// 最近一次完整成功同步的时间（unix 秒）。
    pub last_sync: Option<u64>,
    pub last_attempt: Option<u64>,
    pub last_message: Option<String>,
    /// 推送已开始但未确认成功——下次启动必须补推。
    pub pending_push: bool,
    /// 自动同步暂停到该时间（unix 秒）；冲突时不设时限，解决后恢复。
    pub paused_until: Option<u64>,
    /// 连续失败次数（退避用）。
    pub failures: u32,
    /// 下次自动重试时间（unix 秒）。
    pub next_retry: Option<u64>,
    /// 是否被用户暂停。
    pub paused_by_user: bool,
}

impl RepoState {
    /// 退避：30 秒 → 1 分 → 5 分 → 15 分 → 1 小时（封顶），且不超过 `cap`。
    pub fn schedule_retry_capped(&mut self, cap: u64) {
        self.failures = self.failures.saturating_add(1);
        let secs = match self.failures {
            0 | 1 => 30,
            2 => 60,
            3 => 300,
            4 => 900,
            _ => 3600,
        };
        self.next_retry = Some(now() + secs.min(cap.max(1)));
    }

    /// 不设上限的退避（只有测试用；正式代码走 [`RepoState::schedule_retry_capped`]）。
    #[cfg(test)]
    pub fn schedule_retry(&mut self) {
        self.schedule_retry_capped(u64::MAX);
    }

    pub fn mark_success(&mut self) {
        self.failures = 0;
        self.next_retry = None;
        self.pending_push = false;
        self.last_sync = Some(now());
        self.last_attempt = Some(now());
    }

    pub fn auto_paused_now(&self) -> bool {
        self.paused_by_user
            || self
                .paused_until
                .is_some_and(|t| t > now())
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Ledger {
    /// 以仓库 id（规范化路径）为键，天然有序、稳定。
    pub repos: BTreeMap<String, RepoState>,
}

impl Ledger {
    pub fn get(&self, id: &str) -> Option<&RepoState> {
        self.repos.get(id)
    }

    pub fn entry_or_default(&mut self, id: &str) -> &mut RepoState {
        self.repos.entry(id.to_string()).or_default()
    }

    pub fn remove(&mut self, id: &str) {
        self.repos.remove(id);
    }
}

pub fn load(dir: &Path) -> Ledger {
    let path = dir.join("state.json");
    match fs::read_to_string(&path) {
        Ok(text) => match serde_json::from_str(&text) {
            Ok(l) => l,
            Err(e) => {
                crate::log::warn(&format!("state.json 解析失败，使用空台账：{e}"));
                Ledger::default()
            }
        },
        Err(_) => Ledger::default(),
    }
}

pub fn save(dir: &Path, ledger: &Ledger) -> std::io::Result<()> {
    fs::create_dir_all(dir)?;
    let text = serde_json::to_string(ledger)?;
    let tmp = dir.join("state.json.tmp");
    fs::write(&tmp, text)?;
    if dir.join("state.json").exists() {
        let _ = fs::remove_file(dir.join("state.json"));
    }
    fs::rename(&tmp, dir.join("state.json"))
}

/// 相对时间文案："刚刚 / n分钟前 / n小时前 / n天前"。
pub fn relative_time(secs_ago: u64) -> String {
    match secs_ago {
        0..=59 => "刚刚".into(),
        60..=3599 => format!("{}分钟前", secs_ago / 60),
        3600..=86399 => format!("{}小时前", secs_ago / 3600),
        _ => format!("{}天前", secs_ago / 86400),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_grows() {
        let mut st = RepoState::default();
        st.schedule_retry();
        let t1 = st.next_retry.unwrap();
        st.schedule_retry();
        let t2 = st.next_retry.unwrap();
        assert!(t2 > t1);
        assert_eq!(st.failures, 2);
    }

    #[test]
    fn mark_success_resets() {
        let mut st = RepoState {
            pending_push: true,
            failures: 3,
            next_retry: Some(1),
            ..Default::default()
        };
        st.mark_success();
        assert!(!st.pending_push);
        assert_eq!(st.failures, 0);
        assert_eq!(st.next_retry, None);
        assert!(st.last_sync.is_some());
    }

    #[test]
    fn status_blocks_auto() {
        assert!(Status::Conflict { files: vec![] }.blocks_auto());
        assert!(Status::Attention(Attention::NoIdentity).blocks_auto());
        assert!(!Status::Attention(Attention::Offline).blocks_auto());
        assert!(!Status::Dirty.blocks_auto());
        // 已暂缓拉取不该让仓库退出自动同步：用户提交后，下一次重试就恢复。
        assert!(!Status::Attention(Attention::HeldDirty).blocks_auto());
    }

    #[test]
    fn relative_time_wording() {
        assert_eq!(relative_time(0), "刚刚");
        assert_eq!(relative_time(120), "2分钟前");
        assert_eq!(relative_time(7200), "2小时前");
        assert_eq!(relative_time(172800), "2天前");
    }

    #[test]
    fn ledger_roundtrip() {
        let mut l = Ledger::default();
        let st = l.entry_or_default("d:\\x");
        st.status = Status::Conflict { files: vec!["a.txt".into()] };
        st.pending_push = true;
        let text = serde_json::to_string(&l).unwrap();
        let back: Ledger = serde_json::from_str(&text).unwrap();
        assert_eq!(back, l);
    }
}
