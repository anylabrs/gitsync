//! 同步引擎：预检 → fetch → 快照提交 → 推送 → 变基拉取 → 终态。
//!
//! 纯逻辑（`sync_repo`）不依赖 UI，面板、调度器、关机钩子共用；
//! 引擎（`Engine`）提供工作线程池、逐仓库锁、台账持久化与事件通知。

use std::collections::HashMap;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::time::{Duration, Instant};

use crate::config::{Config, RepoConfig, SyncMode};
use crate::gitio;
use crate::log_error;
use crate::log_info;
use crate::state::{self, Attention, Ledger, RepoState, Status};

/// 一次同步的触发原因。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reason {
    Manual,
    Auto,
    Boot,
    Exit,
    SessionEnd,
}

pub const WORKERS: usize = 3;

/// 进度信号。
pub enum Progress {
    /// 阶段文案（同步中显示）。
    Step(&'static str),
    /// 推送即将开始——立刻落盘 pending_push，进程死掉也能补推。
    PushStarted,
}

#[derive(Debug, Clone)]
pub struct SyncOptions {
    /// 推送超时（会话结束路径用短超时）。
    pub push_timeout: Duration,
    pub skip_pull: bool,
    pub skip_push: bool,
    /// 允许凭据管理器弹窗（用户手动触发时）。自动同步一律 false。
    pub interactive: bool,
}

impl Default for SyncOptions {
    fn default() -> Self {
        Self {
            push_timeout: Duration::from_secs(120),
            skip_pull: false,
            skip_push: false,
            interactive: false,
        }
    }
}

impl SyncOptions {
    /// 按触发原因构造：只有用户亲手点的同步才允许弹窗。
    pub fn for_reason(reason: Reason) -> Self {
        Self {
            interactive: reason == Reason::Manual,
            ..Default::default()
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct SyncOutcome {
    pub success: bool,
    pub status: Status,
    pub branch: Option<String>,
    pub ahead: u32,
    pub behind: u32,
    pub dirty: bool,
    pub committed: bool,
    pub pulled: bool,
    pub pushed: bool,
    pub message: Option<String>,
}

// ---------------------------------------------------------------------------
// 安全检查
// ---------------------------------------------------------------------------

/// 文件名（不区分大小写、仅 basename）命中即拦截。
const SAFETY_NAME_PATTERNS: &[&str] = &[
    ".env",
    ".env.local",
    ".env.*",
    "*.pem",
    "*.p12",
    "*.pfx",
    "*.key",
    "id_rsa*",
    "id_dsa*",
    "id_ecdsa*",
    "id_ed25519*",
    "*.jks",
    "*.keystore",
    "*.kdbx",
    "credentials.json",
];

const SAFETY_MAX_FILE: u64 = 50 * 1024 * 1024;

fn wildcard_match(pattern: &str, name: &str) -> bool {
    let pattern = pattern.to_ascii_lowercase();
    let name = name.to_ascii_lowercase();
    match pattern.split_once('*') {
        None => pattern == name,
        Some((pre, suf)) => {
            name.len() >= pre.len() + suf.len()
                && name.starts_with(pre)
                && name.ends_with(suf)
        }
    }
}

/// 对将要提交的文件做安全检查，返回违规清单。
fn safety_violations(repo: &Path, staged: &[String]) -> Vec<String> {
    let mut bad = Vec::new();
    for f in staged {
        let name = f.rsplit(['/', '\\']).next().unwrap_or(f);
        if SAFETY_NAME_PATTERNS.iter().any(|p| wildcard_match(p, name)) {
            bad.push(f.clone());
            continue;
        }
        let full = repo.join(f);
        if let Ok(meta) = std::fs::metadata(&full) {
            if meta.len() > SAFETY_MAX_FILE {
                bad.push(f.clone());
            }
        }
    }
    bad
}

// ---------------------------------------------------------------------------
// 纯同步逻辑
// ---------------------------------------------------------------------------

/// 对单个仓库执行一次完整同步。可在任意线程调用，不触碰引擎状态。
pub fn sync_repo(
    repo: &RepoConfig,
    opts: &SyncOptions,
    progress: &dyn Fn(Progress),
) -> SyncOutcome {
    let mut oc = SyncOutcome::default();
    let path = &repo.path;

    macro_rules! finish {
        ($status:expr, $msg:expr) => {{
            oc.status = $status;
            oc.message = $msg;
            return oc;
        }};
    }

    progress(Progress::Step("检查"));

    // ---- 预检 ----
    let mut info = match gitio::probe(path) {
        Ok(i) => i,
        Err(att) => finish!(Status::Attention(att), None),
    };

    if !info.unmerged.is_empty() {
        oc.branch = info.branch.clone();
        oc.ahead = info.ahead;
        oc.behind = info.behind;
        oc.dirty = true;
        finish!(
            Status::Conflict {
                files: info.unmerged.clone()
            },
            Some("上次拉取的冲突还没解决".into())
        );
    }
    if gitio::rebase_in_progress(path) {
        finish!(
            Status::Attention(Attention::Rebase),
            Some("有一次未完成的变基，请先处理".into())
        );
    }
    if gitio::index_locked(path) {
        finish!(Status::Attention(Attention::Locked), None);
    }
    if repo.mode == SyncMode::Snapshot && !gitio::has_identity(path) {
        finish!(
            Status::Attention(Attention::NoIdentity),
            Some("快照模式需要 git 提交身份（user.name / user.email）".into())
        );
    }

    // ---- 快照提交（先变干净，空仓库也能借此产生第一个提交）----
    if repo.mode == SyncMode::Snapshot && !info.dirty_files.is_empty() {
        progress(Progress::Step("提交快照"));
        match snapshot_commit(path) {
            Ok(true) => {
                oc.committed = true;
                let after = gitio::probe(path).unwrap_or(info.clone());
                info = after;
            }
            Ok(false) => {}
            Err(msg) => finish!(Status::Attention(Attention::Other { message: msg }), None),
        }
    }

    let Some(branch) = info.branch.clone() else {
        oc.dirty = !info.dirty_files.is_empty();
        finish!(
            if oc.dirty {
                Status::Dirty
            } else {
                Status::Synced
            },
            Some("空仓库，还没有提交".into())
        );
    };
    oc.branch = Some(branch.clone());

    // ---- 上游解析 ----
    let mut has_upstream = info.upstream.is_some();
    let mut first_push = false;
    if !has_upstream {
        progress(Progress::Step("检查远程分支"));
        if gitio::remote_has_branch(path, "origin", &branch, opts.interactive) {
            let _ = gitio::set_upstream(path, "origin", &branch);
            has_upstream = true;
        } else if repo.mode == SyncMode::Snapshot {
            first_push = true;
        } else {
            finish!(
                Status::Attention(Attention::NoUpstream),
                Some(format!("远程 origin 没有 {branch} 分支，请先手动推送一次"))
            );
        }
    }

    // ---- fetch ----
    progress(Progress::Step("获取远程"));
    match gitio::fetch(path, "origin", opts.interactive) {
        Ok(out) if out.ok() => {}
        Ok(out) => finish!(Status::Attention(gitio::classify(&out.stderr)), None),
        Err(e) => finish!(
            Status::Attention(match e {
                gitio::Fail::Timeout(_) => Attention::Timeout,
                other => Attention::Other {
                    message: other.to_string()
                },
            }),
            None
        ),
    }

    // fetch 后刷新 ahead/behind。
    let info = match gitio::probe(path) {
        Ok(i) => i,
        Err(att) => finish!(Status::Attention(att), None),
    };
    oc.ahead = info.ahead;
    oc.behind = info.behind;
    oc.dirty = !info.dirty_files.is_empty();
    let ahead = info.ahead;
    let behind = info.behind;

    // ---- 推送（先把手头的推出去；被拒时 fetch+变基再试）----
    let want_push = ahead > 0
        || (first_push && (oc.committed || gitio::has_commits(path)));
    if !opts.skip_push && want_push {
        let mut attempts = 0;
        loop {
            attempts += 1;
            progress(Progress::PushStarted);
            progress(Progress::Step("推送"));
            let result = if first_push && !has_upstream {
                gitio::push_set_upstream(path, "origin", &branch, opts.push_timeout, opts.interactive)
            } else {
                gitio::push(path, "origin", &branch, opts.push_timeout, opts.interactive)
            };
            match result {
                Ok(out) if out.ok() => {
                    oc.pushed = true;
                    oc.ahead = 0;
                    break;
                }
                Ok(out) => {
                    let rejected = ["non-fast-forward", "fetch first", "rejected"]
                        .iter()
                        .any(|s| out.stderr.to_lowercase().contains(s));
                    if rejected && attempts <= 2 && !first_push {
                        let _ = gitio::fetch(path, "origin", opts.interactive);
                        let re = gitio::pull_rebase(path, "origin", &branch, opts.interactive);
                        if !re.map(|o| o.ok()).unwrap_or(false) {
                            let files = gitio::unmerged_files(path);
                            if !files.is_empty() {
                                oc.status = Status::Conflict { files };
                                oc.message = Some("推送时发现远程有新提交，变基产生冲突".into());
                                return oc;
                            }
                        }
                        continue;
                    }
                    oc.status = Status::Attention(gitio::classify(&out.stderr));
                    oc.message = Some(short_err(&out.stderr));
                    return oc;
                }
                Err(gitio::Fail::Timeout(_)) => {
                    oc.status = Status::Attention(Attention::Timeout);
                    oc.message = Some("推送超时".into());
                    return oc;
                }
                Err(e) => {
                    oc.status = Status::Attention(Attention::Other {
                        message: e.to_string(),
                    });
                    return oc;
                }
            }
        }
    }

    // ---- 拉取（变基）----
    if !opts.skip_pull && behind > 0 && has_upstream && !first_push {
        if info.tracked_dirty {
            // 已跟踪的文件有未提交改动，变基会被 git 拒绝。到这里还是这样，说明是提交模式
            // （快照模式已在前面提交干净）。只有未跟踪的新文件时照常拉取，它们不挡变基。
            finish!(
                Status::Attention(Attention::HeldDirty),
                Some("已跟踪的文件有未提交改动，已暂缓拉取；可先提交或暂存".into())
            );
        }
        progress(Progress::Step("拉取远程"));
        match gitio::pull_rebase(path, "origin", &branch, opts.interactive) {
            Ok(out) if out.ok() => {
                oc.pulled = true;
                oc.behind = 0;
            }
            _ => {
                let files = gitio::unmerged_files(path);
                if files.is_empty() {
                    let aborted = gitio::rebase_abort(path).map(|o| o.ok()).unwrap_or(false);
                    if aborted {
                        finish!(
                            Status::Attention(Attention::Other {
                                message: "拉取失败，已自动放弃本次变基".into()
                            }),
                            None
                        );
                    }
                    finish!(
                        Status::Attention(Attention::Other {
                            message: "拉取失败".into()
                        }),
                        None
                    );
                }
                oc.behind = behind;
                finish!(
                    Status::Conflict {
                        files: files.clone()
                    },
                    Some("拉取时产生冲突".into())
                );
            }
        }
    }

    // ---- 终态 ----
    if let Ok(final_info) = gitio::probe(path) {
        oc.ahead = final_info.ahead;
        oc.behind = final_info.behind;
        oc.dirty = !final_info.dirty_files.is_empty();
        oc.branch = final_info.branch.clone();
    }
    oc.success = oc.ahead == 0 && oc.behind == 0 && !oc.status.is_conflict();
    if oc.success {
        let mut parts: Vec<&str> = Vec::new();
        if oc.committed {
            parts.push("已提交快照");
        }
        if oc.pulled {
            parts.push("已拉取远程");
        }
        if oc.pushed {
            parts.push("已推送");
        }
        oc.status = if oc.dirty {
            Status::Dirty
        } else {
            Status::Synced
        };
        oc.message = if parts.is_empty() {
            Some("已是最新".into())
        } else {
            Some(parts.join("，"))
        };
    }
    oc
}

/// 切换分支的结果。
#[derive(Debug, Clone, Default)]
pub struct SwitchOutcome {
    /// 现在是否在目标分支上。
    pub switched: bool,
    pub message: String,
    /// 没切换成时要显示的状态。`None`：仓库还是原来的样子，按本地视图显示即可。
    pub status: Option<Status>,
}

/// 把仓库切到 `target` 分支。可在任意线程调用，不触碰引擎状态。
///
/// 有未提交的改动时不动：改到一半的东西不该跟着切换跑到别的分支上，先让用户提交或贮藏。
pub fn switch_repo(repo: &RepoConfig, target: &str, progress: &dyn Fn(Progress)) -> SwitchOutcome {
    let path = &repo.path;
    let refuse = |status: Option<Status>, message: String| SwitchOutcome {
        switched: false,
        message,
        status,
    };

    progress(Progress::Step("切换分支"));

    if target.is_empty() || target.starts_with('-') {
        return refuse(None, "分支名无效".into());
    }
    let info = match gitio::probe(path) {
        Ok(i) => i,
        Err(att) => return refuse(Some(Status::Attention(att.clone())), att.text()),
    };
    if !info.unmerged.is_empty() {
        return refuse(
            Some(Status::Conflict {
                files: info.unmerged,
            }),
            "有未解决的冲突，先处理再切换".into(),
        );
    }
    if gitio::rebase_in_progress(path) {
        return refuse(
            Some(Status::Attention(Attention::Rebase)),
            "有未完成的变基，先处理再切换".into(),
        );
    }
    if gitio::index_locked(path) {
        return refuse(
            Some(Status::Attention(Attention::Locked)),
            "git 正被占用，稍后再试".into(),
        );
    }
    if info.unborn {
        return refuse(None, "仓库还没有提交，暂时不能切换分支".into());
    }
    if uncommitted_for(repo.mode, &info) {
        return refuse(
            None,
            if info.tracked_dirty {
                "有未提交的改动，先提交或贮藏再切换".into()
            } else {
                // 走到这里只可能是快照模式：贮藏帮不上忙，同步一下才会把新文件提交成快照。
                "有未提交的新文件，快照模式先点「立即同步」提交成快照再切换".into()
            },
        );
    }
    if info.branch.as_deref() == Some(target) {
        return SwitchOutcome {
            switched: true,
            message: format!("已经在 {target} 上"),
            status: None,
        };
    }
    // 目标只在 origin 上时，git 会新建同名本地分支并跟踪它。
    match gitio::switch_branch(path, target) {
        Ok(out) if out.ok() => SwitchOutcome {
            switched: true,
            message: format!("已切换到 {target}"),
            status: None,
        },
        Ok(out) => refuse(
            None,
            format!("没有切换到 {target}：{}", git_error(&out.stderr)),
        ),
        Err(e) => refuse(
            Some(Status::Attention(gitio::fail_to_attention(e))),
            format!("没有切换到 {target}：git 命令没有完成"),
        ),
    }
}

/// 切换分支眼里的「有未提交的改动」。
///
/// 提交模式只看已跟踪的文件：新文件它本来就不碰，切换时原样留在工作区。
/// 快照模式会连新文件一起提交成快照，所以新文件同样是没提交的内容，不能跟着跑到别的分支上。
fn uncommitted_for(mode: SyncMode, info: &gitio::RepoInfo) -> bool {
    if mode == SyncMode::Snapshot {
        !info.dirty_files.is_empty()
    } else {
        info.tracked_dirty
    }
}

/// git 报错的开头一句，带上它点名的文件（最多三个）。
///
/// `short_err` 取的是最后一行，而 git 的输出常常以「Aborting」收尾，看不出原因。
fn git_error(stderr: &str) -> String {
    let mut lines = stderr.lines().skip_while(|l| l.trim().is_empty());
    let head = lines
        .next()
        .unwrap_or("")
        .trim()
        .trim_start_matches("error: ")
        .trim_start_matches("fatal: ")
        .trim_end_matches(':');
    let mut message: String = head.chars().take(200).collect();
    // 紧跟其后、缩进的行是 git 点名的文件。
    let files: Vec<&str> = lines
        .take_while(|l| l.starts_with([' ', '\t']) && !l.trim().is_empty())
        .take(3)
        .map(str::trim)
        .collect();
    if !files.is_empty() {
        message.push('：');
        message.push_str(&files.join("、"));
    }
    message
}

/// 快照提交：add -A → 安全检查 → commit。返回是否真的产生了提交。
fn snapshot_commit(path: &Path) -> Result<bool, String> {
    let out = gitio::add_all(path).map_err(|e| e.to_string())?;
    if !out.ok() {
        return Err(short_err(&out.stderr));
    }
    let staged = gitio::staged_files(path);
    if staged.is_empty() {
        return Ok(false); // 改动全被 ignore
    }
    let bad = safety_violations(path, &staged);
    if !bad.is_empty() {
        // 撤销暂存，保持工作区原样。
        let _ = gitio::run(path, &["reset"], Duration::from_secs(30));
        return Err(format!(
            "安全检查拦截：{}（请自行处理后再同步）",
            bad.iter().take(3).cloned().collect::<Vec<_>>().join("、")
        ));
    }
    let msg = format!("sync: {}", timestamp_text());
    let out = gitio::commit(path, &msg).map_err(|e| e.to_string())?;
    if !out.ok() {
        return Err(short_err(&out.stderr));
    }
    Ok(true)
}

/// 本地时间（UTC+8）的 "YYYY-MM-DD HH:MM"。
pub fn timestamp_text() -> String {
    let secs = state::now() as i64 + 8 * 3600;
    let days = secs.div_euclid(86400);
    let rem = secs.rem_euclid(86400);
    let (h, mi) = (rem / 3600, (rem % 3600) / 60);
    // civil_from_days（Howard Hinnant 算法）
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}-{m:02}-{d:02} {h:02}:{mi:02}")
}

fn short_err(stderr: &str) -> String {
    let line = stderr.trim().lines().last().unwrap_or("");
    line.chars().take(200).collect()
}

/// 同步结果的一句话描述（写日志用）。
fn describe_outcome(oc: &SyncOutcome) -> String {
    let head = if oc.success { "完成" } else { "未完成" };
    let detail = oc
        .message
        .as_deref()
        .map(|m| m.chars().take(120).collect::<String>())
        .filter(|m| !m.is_empty());
    // 没成功时把状态也带上，例如「认证失败」。
    let state = (!oc.success).then(|| oc.status.label());
    let mut parts: Vec<String> = vec![head.to_string()];
    parts.extend(state);
    parts.extend(detail);
    parts.join("，")
}

fn short_name(file: &str) -> String {
    file.rsplit(['/', '\\']).next().unwrap_or(file).to_string()
}

// ---------------------------------------------------------------------------
// 引擎
// ---------------------------------------------------------------------------

#[derive(Debug)]
enum Job {
    Sync { id: String, reason: Reason },
    Resolve { id: String },
    AbortPull { id: String },
    /// 切换分支，成功后立刻同步一次。
    Switch { id: String, target: String },
    /// 贮藏未提交的改动。
    Stash { id: String },
    /// 本地状态刷新（不联网）。
    Refresh { id: String },
    /// 添加仓库前的探测。
    Probe { path: PathBuf, generation: u64 },
    /// 分支菜单用：读一次分支列表。
    Branches { id: String, generation: u64 },
    /// 测试用：模拟一个中途崩溃的同步 / 刷新任务。
    #[cfg(test)]
    Boom {
        id: String,
        as_refresh: bool,
    },
}

impl Job {
    /// 这个任务针对的仓库（探测任务没有）。
    ///
    /// 读分支列表也不算：它出错不该动仓库的状态，那次状态可能正属于进行中的同步。
    fn repo_id(&self) -> Option<&str> {
        match self {
            Job::Sync { id, .. }
            | Job::Resolve { id }
            | Job::AbortPull { id }
            | Job::Switch { id, .. }
            | Job::Stash { id }
            | Job::Refresh { id } => Some(id),
            #[cfg(test)]
            Job::Boom { id, .. } => Some(id),
            Job::Probe { .. } | Job::Branches { .. } => None,
        }
    }

    /// 入队时是否计入了活动数（同步、解决冲突、放弃拉取、切换分支、贮藏改动计入；
    /// 刷新、探测、读分支列表不计入）。
    fn counted(&self) -> bool {
        match self {
            Job::Sync { .. }
            | Job::Resolve { .. }
            | Job::AbortPull { .. }
            | Job::Switch { .. }
            | Job::Stash { .. } => true,
            #[cfg(test)]
            Job::Boom { as_refresh, .. } => !*as_refresh,
            Job::Refresh { .. } | Job::Probe { .. } | Job::Branches { .. } => false,
        }
    }
}

/// 任务开始前记下的信息：万一它中途崩溃，靠这些把痕迹收拾干净。
struct JobCrash {
    id: Option<String>,
    counted: bool,
    /// 探测任务：崩溃后要给「添加仓库」对话框一个交代，别让它一直转圈。
    probe: Option<(PathBuf, u64)>,
    /// 读分支列表：同样要给分支菜单一个交代。
    branches: Option<(String, u64)>,
}

impl JobCrash {
    fn of(job: &Job) -> Self {
        Self {
            id: job.repo_id().map(str::to_string),
            counted: job.counted(),
            probe: match job {
                Job::Probe { path, generation } => Some((path.clone(), *generation)),
                _ => None,
            },
            branches: match job {
                Job::Branches { id, generation } => Some((id.clone(), *generation)),
                _ => None,
            },
        }
    }
}

/// 把 panic 的内容变成一行能写进日志的文字。
fn panic_text(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "未知错误".into()
    }
}

/// 探测结果：给「添加仓库」对话框看的本地信息（不联网）。
#[derive(Debug, Clone)]
pub struct ProbeInfo {
    pub branch: Option<String>,
    pub upstream: Option<String>,
    pub remote: Option<String>,
    pub changed: usize,
}

#[derive(Debug, Clone)]
pub enum Event {
    /// 台账有更新。
    RepoUpdated,
    /// 配置有更新（添加/移除仓库、改设置）。
    ConfigChanged,
    Conflict { id: String },
    ResolveDone { id: String, ok: bool },
    /// 一批同步做完。`manual`：这一轮是用户点的（界面给提示；自动同步按间隔跑很多次，不打扰）。
    BatchDone { manual: bool },
    /// 退出同步完成，可以真正退出。
    QuitReady { pushed: usize, unresolved: Vec<String> },
    /// 探测结果。
    Probed {
        path: PathBuf,
        generation: u64,
        result: Result<ProbeInfo, Attention>,
    },
    /// 分支列表，给切换分支的菜单用。
    Branches {
        id: String,
        generation: u64,
        result: Result<BranchMenu, Attention>,
    },
    /// 分支切换结束。`ok`：已经在目标分支上，并且随后的同步也完成了。
    Switched { id: String, ok: bool, message: String },
    /// 贮藏改动结束。
    Stashed { id: String, ok: bool, message: String },
}

/// 分支菜单要的数据。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BranchMenu {
    pub branches: Vec<gitio::Branch>,
    /// 有未提交的改动，现在不能切换（见 [`uncommitted_for`]）。
    pub blocked: bool,
    /// 已跟踪的文件有改动：贮藏（stash）能解决。
    pub can_stash: bool,
}

#[derive(Default)]
struct ExitState {
    pushed: usize,
    unresolved: Vec<String>,
}

type LockMap = Arc<Mutex<HashMap<String, Arc<Mutex<()>>>>>;

pub struct Engine {
    pub dir: PathBuf,
    pub cfg: Arc<Mutex<Config>>,
    pub ledger: Arc<Mutex<Ledger>>,
    locks: LockMap,
    event_tx: mpsc::Sender<Event>,
    pub events: Mutex<mpsc::Receiver<Event>>,
    job_tx: Mutex<mpsc::Sender<Job>>,
    /// 界面的唤醒器：发完事件调用它，事件循环才会跑 `update` 并重绘。
    waker: Mutex<Option<cpui::Waker>>,
    /// 调度器的叫醒铃：配置或台账一变就敲一下，让它重新计算下一次到期时刻。
    kick: Arc<(Mutex<u64>, Condvar)>,
    active: AtomicUsize,
    exiting: AtomicBool,
    exit_state: Mutex<ExitState>,
    /// 这一轮里有用户手动点的同步（做完时界面给提示；自动的那轮不打扰）。
    manual_batch: AtomicBool,
}

pub fn reason_label(reason: Reason) -> &'static str {
    match reason {
        Reason::Manual => "手动",
        Reason::Auto => "定时",
        Reason::Boot => "登录后",
        Reason::Exit => "退出前",
        Reason::SessionEnd => "关机前",
    }
}

fn repo_lock(map: &LockMap, id: &str) -> Arc<Mutex<()>> {
    map.lock().unwrap().entry(id.to_string()).or_default().clone()
}

/// 只看本地（不联网）得出的状态视图。
#[derive(Debug, Clone, Default)]
pub struct LocalView {
    pub status: Status,
    pub branch: Option<String>,
    pub ahead: u32,
    pub behind: u32,
    pub dirty: bool,
}

/// 把本地视图写进台账的状态字段（上次同步时间、暂停等保持不变）。
///
/// 正在同步的仓库不动：它的状态归同步流程管。
fn apply_view(st: &mut RepoState, view: &LocalView) {
    if matches!(st.status, Status::Syncing { .. }) {
        return;
    }
    write_view(st, view);
}

/// 无条件写入本地视图。给「任务结束时仓库还是『同步中』」的场合用：切换分支、贮藏改动
/// 收尾时状态正是自己置的「同步中」，`apply_view` 会跳过。
fn write_view(st: &mut RepoState, view: &LocalView) {
    st.status = view.status.clone();
    st.branch.clone_from(&view.branch);
    st.ahead = view.ahead;
    st.behind = view.behind;
    st.dirty = view.dirty;
}

pub fn local_view(repo: &RepoConfig) -> LocalView {
    let info = match gitio::probe(&repo.path) {
        Ok(i) => i,
        Err(att) => {
            return LocalView {
                status: Status::Attention(att),
                ..Default::default()
            }
        }
    };
    let mut view = LocalView {
        branch: info.branch,
        ahead: info.ahead,
        behind: info.behind,
        dirty: !info.dirty_files.is_empty(),
        ..Default::default()
    };
    view.status = if !info.unmerged.is_empty() {
        Status::Conflict {
            files: info.unmerged,
        }
    } else if gitio::rebase_in_progress(&repo.path) {
        Status::Attention(Attention::Rebase)
    } else {
        match (info.ahead, info.behind) {
            (0, 0) if view.dirty => Status::Dirty,
            (0, 0) => Status::Synced,
            (ahead, 0) => Status::Ahead { n: ahead },
            (0, behind) => Status::Behind { n: behind },
            (ahead, behind) => Status::Diverged { ahead, behind },
        }
    };
    view
}

fn probe_for_add(path: &Path) -> Result<ProbeInfo, Attention> {
    let info = gitio::probe(path)?;
    Ok(ProbeInfo {
        branch: info.branch,
        upstream: info.upstream,
        remote: gitio::remote_url(path, "origin"),
        changed: info.dirty_files.len() + info.unmerged.len(),
    })
}

impl Engine {
    pub fn start(dir: PathBuf, cfg: Arc<Mutex<Config>>, ledger: Arc<Mutex<Ledger>>) -> Arc<Self> {
        let (event_tx, events) = mpsc::channel();
        let (job_tx, job_rx) = mpsc::channel::<Job>();
        let job_rx = Arc::new(Mutex::new(job_rx));
        let engine = Arc::new(Self {
            dir,
            cfg,
            ledger,
            locks: Arc::new(Mutex::new(HashMap::new())),
            event_tx,
            events: Mutex::new(events),
            job_tx: Mutex::new(job_tx),
            waker: Mutex::new(None),
            kick: Arc::new((Mutex::new(0), Condvar::new())),
            active: AtomicUsize::new(0),
            exiting: AtomicBool::new(false),
            exit_state: Mutex::new(ExitState::default()),
            manual_batch: AtomicBool::new(false),
        });
        for i in 0..WORKERS {
            let engine = engine.clone();
            let rx = job_rx.clone();
            std::thread::Builder::new()
                .name(format!("gitsync-worker-{i}"))
                .spawn(move || loop {
                    let Ok(job) = rx.lock().unwrap().recv() else { break };
                    // 任务出错不能把工作线程带走：线程没了，之后的所有任务（包括定时同步）
                    // 都会被静默丢弃。接住它、记进日志、把状态复位，然后接着干活。
                    let crash = JobCrash::of(&job);
                    if let Err(payload) =
                        catch_unwind(AssertUnwindSafe(|| engine.run_job(job)))
                    {
                        let message = panic_text(payload.as_ref());
                        // 复位动作自己再出错，同样不能带走线程。
                        let _ = catch_unwind(AssertUnwindSafe(|| {
                            engine.job_crashed(&crash, &message)
                        }));
                    }
                })
                .expect("spawn worker");
        }
        engine
    }

    /// 注册界面唤醒器。界面每次 `update` 都可以调用，只有第一次生效。
    pub fn wake_with(&self, waker: cpui::Waker) {
        let mut slot = self.waker.lock().unwrap();
        if slot.is_none() {
            *slot = Some(waker);
        }
    }

    fn wake(&self) {
        if let Some(waker) = self.waker.lock().unwrap().as_ref() {
            waker.wake();
        }
    }

    /// 调度器用它等待：计数一变就醒来。
    pub fn scheduler_kick(&self) -> Arc<(Mutex<u64>, Condvar)> {
        self.kick.clone()
    }

    fn kick_scheduler(&self) {
        let mut count = self.kick.0.lock().unwrap();
        *count += 1;
        self.kick.1.notify_all();
    }

    fn notify(&self, ev: Event) {
        let _ = self.event_tx.send(ev);
        self.wake();
        self.kick_scheduler();
    }

    /// 修改台账并落盘。
    pub fn update_repo(&self, id: &str, f: impl FnOnce(&mut RepoState)) {
        {
            let mut ledger = self.ledger.lock().unwrap();
            f(ledger.entry_or_default(id));
            if let Err(e) = state::save(&self.dir, &ledger) {
                log_error!("台账保存失败：{e}");
            }
        }
        self.notify(Event::RepoUpdated);
    }

    /// 修改配置的唯一入口：改内存里的配置、落盘、通知界面。返回改后的副本。
    pub fn update_config(&self, f: impl FnOnce(&mut Config)) -> Config {
        let cfg = {
            let mut guard = self.cfg.lock().unwrap();
            f(&mut guard);
            if let Err(e) = crate::config::save(&self.dir, &guard) {
                log_error!("配置保存失败：{e}");
            }
            guard.clone()
        };
        self.notify(Event::ConfigChanged);
        cfg
    }

    /// 添加仓库。成功返回它的 id；已在列表中返回 Err。
    pub fn add_repo(&self, repo: RepoConfig) -> Result<String, &'static str> {
        let mut added = None;
        self.update_config(|cfg| {
            if !cfg.contains_path(&repo.path) {
                added = Some(repo.id());
                cfg.repos.push(repo);
            }
        });
        added.ok_or("该仓库已在列表中")
    }

    pub fn remove_repo(&self, id: &str) {
        self.update_config(|cfg| cfg.repos.retain(|r| r.id() != id));
        {
            let mut ledger = self.ledger.lock().unwrap();
            ledger.remove(id);
            let _ = state::save(&self.dir, &ledger);
        }
    }

    /// 启动时的对账：清掉已移除仓库的台账、把上次被中断的「同步中」复位，
    /// 然后刷新全部仓库的本地状态（不联网）。
    pub fn reconcile(&self) {
        let cfg = self.cfg.lock().unwrap().clone();
        {
            let mut ledger = self.ledger.lock().unwrap();
            ledger
                .repos
                .retain(|id, _| cfg.repos.iter().any(|r| r.id() == *id));
            let mut interrupted = 0;
            for st in ledger.repos.values_mut() {
                if st.status.in_progress() {
                    st.status = Status::Checking;
                    interrupted += 1;
                }
            }
            let _ = state::save(&self.dir, &ledger);
            if interrupted > 0 {
                log_info!("上次运行被中断，{interrupted} 个仓库的「同步中」已复位");
            }
        }
        log_info!("启动对账：刷新 {} 个仓库的本地状态", cfg.repos.len());
        for repo in &cfg.repos {
            self.dispatch(Job::Refresh { id: repo.id() });
        }
    }

    pub fn is_busy(&self) -> bool {
        self.is_exiting() || self.active.load(Ordering::SeqCst) > 0
    }

    /// 进行中的同步任务数（退出窗口显示进度用）。
    pub fn active_count(&self) -> usize {
        self.active.load(Ordering::SeqCst)
    }

    pub fn is_exiting(&self) -> bool {
        self.exiting.load(Ordering::SeqCst)
    }

    /// 计入活动数的任务：同步、解决冲突。
    fn enqueue(&self, job: Job) {
        if matches!(&job, Job::Sync { reason: Reason::Manual, .. }) {
            self.manual_batch.store(true, Ordering::SeqCst);
        }
        self.active.fetch_add(1, Ordering::SeqCst);
        let _ = self.job_tx.lock().unwrap().send(job);
    }

    /// 不计入活动数的短任务：刷新、探测。
    fn dispatch(&self, job: Job) {
        let _ = self.job_tx.lock().unwrap().send(job);
    }

    /// 手动触发单个仓库。
    pub fn sync_one(&self, id: &str, reason: Reason) {
        if self.is_exiting() {
            return;
        }
        self.update_repo(id, |st| {
            st.status = Status::Syncing {
                step: "排队".into(),
            };
        });
        self.enqueue(Job::Sync { id: id.into(), reason });
    }

    /// 批量入队。selector 返回 true 的仓库参与本轮。返回入队数量。
    pub fn sync_selected(
        &self,
        reason: Reason,
        selector: impl Fn(&RepoConfig, &RepoState) -> bool,
    ) -> usize {
        if self.is_exiting() {
            return 0;
        }
        let cfg = self.cfg.lock().unwrap().clone();
        let entries: Vec<(RepoConfig, RepoState)> = {
            let ledger = self.ledger.lock().unwrap();
            cfg.repos
                .iter()
                .map(|r| (r.clone(), ledger.get(&r.id()).cloned().unwrap_or_default()))
                .collect()
        };
        let mut n = 0;
        for (repo, st) in entries {
            if selector(&repo, &st) {
                let id = repo.id();
                self.update_repo(&id, |s| {
                    s.status = Status::Syncing {
                        step: "排队".into(),
                    };
                });
                self.enqueue(Job::Sync { id, reason });
                n += 1;
            }
        }
        if n == 0 {
            self.notify(Event::BatchDone {
                manual: reason == Reason::Manual,
            });
        }
        n
    }

    /// 手动「全部同步」：跳过冲突/需要处理中的仓库。
    pub fn sync_all_manual(&self) -> usize {
        self.sync_selected(Reason::Manual, |_repo, st| {
            !st.status.blocks_auto() && !st.status.in_progress()
        })
    }

    /// 开始退出同步：快照模式脏仓库、有未推送提交的仓库都补一遍。
    /// 返回本轮任务总数（含正在跑的）；0 时立即发 QuitReady。
    pub fn begin_exit(&self) -> usize {
        self.exiting.store(true, Ordering::SeqCst);
        {
            let mut ex = self.exit_state.lock().unwrap();
            ex.pushed = 0;
            ex.unresolved.clear();
        }
        let cfg = self.cfg.lock().unwrap().clone();
        let ledger = self.ledger.lock().unwrap();
        let settings_on = cfg.settings.push_on_exit;
        for repo in &cfg.repos {
            let id = repo.id();
            let st = ledger.get(&id).cloned().unwrap_or_default();
            if st.status.blocks_auto() {
                self.exit_state
                    .lock()
                    .unwrap()
                    .unresolved
                    .push(repo.display_name());
                continue;
            }
            let needs = settings_on
                && repo.push_on_exit
                && (st.pending_push
                    || matches!(st.status, Status::Ahead { .. } | Status::Diverged { .. })
                    || (repo.mode == SyncMode::Snapshot && st.dirty));
            if needs {
                self.enqueue(Job::Sync {
                    id,
                    reason: Reason::Exit,
                });
            }
        }
        drop(ledger);
        let total = self.active.load(Ordering::SeqCst);
        if total == 0 {
            let ex = self.exit_state.lock().unwrap();
            let _ = self.event_tx.send(Event::QuitReady {
                pushed: ex.pushed,
                unresolved: ex.unresolved.clone(),
            });
        }
        total
    }

    /// 关机钩子用：预算内的尽力保存。先逐仓库快照提交，再用剩余预算并行推送。
    /// 返回 (已提交快照数, 已推送数, 未完成数)。
    pub fn session_save(&self, budget: Duration) -> (usize, usize, usize) {
        let deadline = Instant::now() + budget;
        let cfg = self.cfg.lock().unwrap().clone();
        let mut committed = 0;
        let mut pushed = 0;
        let mut pending = 0;

        // 阶段一：本地快照提交（快、稳，提交进了历史就不会丢）。
        for repo in &cfg.repos {
            if !cfg.settings.push_on_exit || !repo.push_on_exit {
                continue;
            }
            let id = repo.id();
            let lock = repo_lock(&self.locks, &id);
            let Ok(_guard) = lock.try_lock() else {
                continue; // 正在同步的仓库不动它
            };
            let st = self
                .ledger
                .lock()
                .unwrap()
                .get(&id)
                .cloned()
                .unwrap_or_default();
            if st.status.blocks_auto() {
                pending += 1;
                continue;
            }
            let needs_commit = repo.mode == SyncMode::Snapshot && st.dirty;
            let needs_push = st.pending_push;
            if !needs_commit && !needs_push {
                continue;
            }
            if Instant::now() > deadline - Duration::from_secs(2) {
                // 没时间了：只标记待推送，开机补做。
                self.update_repo(&id, |st| st.pending_push = true);
                pending += 1;
                continue;
            }
            let opts = SyncOptions {
                skip_pull: true,
                skip_push: true,
                ..Default::default()
            };
            let oc = sync_repo(repo, &opts, &|_| {});
            self.apply_outcome(&id, Reason::SessionEnd, &oc);
            if oc.committed {
                committed += 1;
            }
            if !oc.pushed {
                self.update_repo(&id, |st| st.pending_push = true);
            }
        }

        // 阶段二：用剩余预算并行推送。
        let remain = deadline.saturating_duration_since(Instant::now());
        if remain > Duration::from_secs(1) {
            let jobs: Vec<(String, RepoConfig)> = {
                let ledger = self.ledger.lock().unwrap();
                cfg.repos
                    .iter()
                    .filter(|r| ledger.get(&r.id()).is_some_and(|s| s.pending_push))
                    .map(|r| (r.id(), r.clone()))
                    .collect()
            };
            let mut handles = Vec::new();
            for (id, repo) in jobs {
                let locks = self.locks.clone();
                let ledger = self.ledger.clone();
                let dir = self.dir.clone();
                let handle = std::thread::spawn(move || {
                    let lock = repo_lock(&locks, &id);
                    let Ok(_g) = lock.try_lock() else {
                        return (id, false);
                    };
                    let opts = SyncOptions {
                        push_timeout: Duration::from_secs(3),
                        skip_pull: true,
                        skip_push: false,
                        ..Default::default()
                    };
                    let oc = sync_repo(&repo, &opts, &|_| {});
                    // 直接更新台账。
                    {
                        let mut l = ledger.lock().unwrap();
                        let st = l.entry_or_default(&id);
                        st.status = oc.status.clone();
                        st.branch = oc.branch.clone();
                        st.ahead = oc.ahead;
                        st.behind = oc.behind;
                        st.dirty = oc.dirty;
                        st.last_message = oc.message.clone();
                        st.last_attempt = Some(state::now());
                        if oc.success {
                            st.mark_success();
                        }
                        if !oc.pushed {
                            st.pending_push = true;
                        }
                        let _ = state::save(&dir, &l);
                    }
                    (id.clone(), oc.pushed)
                });
                handles.push(handle);
            }
            for h in handles {
                match h.join() {
                    Ok((_id, true)) => pushed += 1,
                    Ok((id, false)) => {
                        self.update_repo(&id, |st| st.pending_push = true);
                        pending += 1;
                    }
                    Err(_) => pending += 1,
                }
            }
        }
        (committed, pushed, pending)
    }

    fn run_job(&self, job: Job) {
        match job {
            Job::Sync { id, reason } => {
                let lock = repo_lock(&self.locks, &id);
                let _guard = lock.lock().unwrap();
                let Some(repo) = self.repo_of(&id) else {
                    self.forget_removed(&id);
                    return;
                };
                let opts = SyncOptions::for_reason(reason);
                let began = Instant::now();
                let outcome = sync_repo(&repo, &opts, &|p| self.progress(&id, p));
                // 每一次同步都留痕，事后能核对「到底有没有按间隔跑」。
                log_info!(
                    "同步[{}] {}：{}（{} 毫秒）",
                    reason_label(reason),
                    repo.display_name(),
                    describe_outcome(&outcome),
                    began.elapsed().as_millis()
                );
                let success = outcome.success;
                let conflict = outcome.status.is_conflict();
                let was_exit = reason == Reason::Exit;
                self.apply_outcome(&id, reason, &outcome);
                if was_exit {
                    let mut ex = self.exit_state.lock().unwrap();
                    if success {
                        ex.pushed += 1;
                    } else {
                        ex.unresolved.push(repo.display_name());
                    }
                }
                if conflict {
                    self.notify(Event::Conflict { id });
                }
                self.active.fetch_sub(1, Ordering::SeqCst);
                self.finish_check();
            }
            Job::Resolve { id } => {
                let ok = self.do_resolve(&id);
                self.notify(Event::ResolveDone { id, ok });
                self.active.fetch_sub(1, Ordering::SeqCst);
                self.finish_check();
            }
            Job::AbortPull { id } => {
                self.do_abort(&id);
                self.active.fetch_sub(1, Ordering::SeqCst);
                self.finish_check();
            }
            Job::Switch { id, target } => {
                self.do_switch(&id, &target);
                self.active.fetch_sub(1, Ordering::SeqCst);
                self.finish_check();
            }
            Job::Stash { id } => {
                self.do_stash(&id);
                self.active.fetch_sub(1, Ordering::SeqCst);
                self.finish_check();
            }
            Job::Refresh { id } => self.do_refresh(&id),
            #[cfg(test)]
            Job::Boom { id, .. } => panic!("测试用：模拟任务中途崩溃（{id}）"),
            Job::Probe { path, generation } => {
                let result = probe_for_add(&path);
                self.notify(Event::Probed {
                    path,
                    generation,
                    result,
                });
            }
            Job::Branches { id, generation } => {
                // 菜单要知道有没有未提交的改动：有的话分支项全部禁用，只留「贮藏改动」。
                // 和切换用的是同一次预检，所以这里读不出来时菜单直接说明原因。
                let result = self
                    .repo_of(&id)
                    .ok_or(Attention::Missing)
                    .and_then(|repo| {
                        let info = gitio::probe(&repo.path)?;
                        let branches = gitio::branches(&repo.path)?;
                        Ok(BranchMenu {
                            branches,
                            blocked: uncommitted_for(repo.mode, &info),
                            can_stash: info.tracked_dirty,
                        })
                    });
                self.notify(Event::Branches {
                    id,
                    generation,
                    result,
                });
            }
        }
    }

    /// 配置里的仓库；已被移除时为 None。
    fn repo_of(&self, id: &str) -> Option<RepoConfig> {
        self.cfg.lock().unwrap().repo(id).cloned()
    }

    /// 把同步流程的进度写进台账。
    fn progress(&self, id: &str, p: Progress) {
        match p {
            Progress::Step(s) => self.update_repo(id, |st| {
                st.status = Status::Syncing {
                    step: s.into(),
                };
            }),
            Progress::PushStarted => self.update_repo(id, |st| st.pending_push = true),
        }
    }

    /// 计入活动数的任务发现仓库已被移除：清掉它的台账项，别留下永远的「排队」。
    fn forget_removed(&self, id: &str) {
        {
            let mut ledger = self.ledger.lock().unwrap();
            ledger.remove(id);
            let _ = state::save(&self.dir, &ledger);
        }
        self.active.fetch_sub(1, Ordering::SeqCst);
        self.finish_check();
    }

    /// 用本地视图刷新台账的状态字段（保留上次同步时间、暂停等）。
    fn do_refresh(&self, id: &str) {
        let Some(repo) = self.cfg.lock().unwrap().repo(id).cloned() else {
            return;
        };
        let lock = repo_lock(&self.locks, id);
        let _guard = lock.lock().unwrap();
        {
            let ledger = self.ledger.lock().unwrap();
            if ledger
                .get(id)
                .is_some_and(|s| matches!(s.status, Status::Syncing { .. }))
            {
                return; // 正在同步的仓库由同步流程负责它的状态
            }
        }
        let view = local_view(&repo);
        // 写回时再确认一次：探测的那几百毫秒里如果已经开始同步，就不能盖掉同步流程写的状态，
        // 否则调度器会以为它又到期了，重复排一次同步。
        self.update_repo(id, |st| apply_view(st, &view));
    }

    /// 活动数减一，减到 0 为止（崩溃的任务可能已经销过账）。
    fn release_active(&self) {
        let mut v = self.active.load(Ordering::SeqCst);
        while v > 0 {
            match self
                .active
                .compare_exchange_weak(v, v - 1, Ordering::SeqCst, Ordering::SeqCst)
            {
                Ok(_) => break,
                Err(cur) => v = cur,
            }
        }
    }

    /// 任务中途崩溃。记进日志；计入了活动数的要销账，否则「全部同步」的结束提示和
    /// 退出流程会一直等；仓库也不能停在「排队/同步中」，否则调度器会一直跳过它。
    fn job_crashed(&self, crash: &JobCrash, message: &str) {
        log_error!("任务出错（内部错误）：{message}");
        if crash.counted {
            self.release_active();
        }
        if let Some((path, generation)) = &crash.probe {
            self.notify(Event::Probed {
                path: path.clone(),
                generation: *generation,
                result: Err(Attention::Other {
                    message: format!("内部错误：{message}"),
                }),
            });
        }
        if let Some((id, generation)) = &crash.branches {
            self.notify(Event::Branches {
                id: id.clone(),
                generation: *generation,
                result: Err(Attention::Other {
                    message: format!("内部错误：{message}"),
                }),
            });
        }
        // 锁可能已被这次崩溃毒化：照常取用里面的数据（它们是完整的），不要连锁崩溃。
        let mut refresh_next: Option<String> = None;
        if let Some(id) = &crash.id {
            let cap = self
                .cfg
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .settings
                .interval_secs();
            let mut ledger = self
                .ledger
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(st) = ledger.repos.get_mut(id) {
                if st.status.in_progress() {
                    if crash.counted {
                        // 同步中途出错：仓库现在到底是什么样子只有 git 知道，重新探测一遍；
                        // 稍后按退避重试，别卡死也别立刻反复出错。
                        st.status = Status::Checking;
                        st.last_attempt = Some(state::now());
                        st.schedule_retry_capped(cap);
                        refresh_next = Some(id.clone());
                    } else {
                        // 刷新本身出错：不再触发刷新（可能每次都错），明明白白显示出来。
                        st.status = Status::Attention(Attention::Other {
                            message: format!("内部错误：{message}"),
                        });
                    }
                }
            }
            let _ = state::save(&self.dir, &ledger);
            drop(ledger);
            self.notify(Event::RepoUpdated);
        }
        if let Some(id) = refresh_next {
            self.dispatch(Job::Refresh { id });
        }
        self.finish_check();
    }

    fn finish_check(&self) {
        if self.active.load(Ordering::SeqCst) != 0 {
            return;
        }
        if self.exiting.load(Ordering::SeqCst) {
            let ex = self.exit_state.lock().unwrap();
            let _ = self.event_tx.send(Event::QuitReady {
                pushed: ex.pushed,
                unresolved: ex.unresolved.clone(),
            });
            self.wake();
        } else {
            self.notify(Event::BatchDone {
                manual: self.manual_batch.swap(false, Ordering::SeqCst),
            });
        }
    }

    /// 把结果写进台账。
    fn apply_outcome(&self, id: &str, _reason: Reason, oc: &SyncOutcome) {
        // 失败后的重试间隔不超过用户设的同步间隔：设了 5 分钟，最多 5 分钟就会再试一次。
        let retry_cap = self
            .cfg
            .lock()
            .unwrap()
            .settings
            .interval_secs();
        self.update_repo(id, |st| {
            st.status = oc.status.clone();
            st.branch = oc.branch.clone();
            st.ahead = oc.ahead;
            st.behind = oc.behind;
            st.dirty = oc.dirty;
            st.last_message = oc.message.clone();
            st.last_attempt = Some(state::now());
            if oc.success {
                st.mark_success();
            } else if let Status::Attention(a) = &oc.status {
                if a.transient() {
                    st.schedule_retry_capped(retry_cap);
                } else {
                    st.next_retry = None;
                }
            } else if oc.status.is_conflict() {
                st.next_retry = None;
                st.failures = 0;
            }
        });
    }

    /// 用编辑器逐个解决冲突，然后 continue + 推送。阻塞运行，须在工作线程。
    fn do_resolve(&self, id: &str) -> bool {
        let cfg = self.cfg.lock().unwrap().clone();
        let Some(repo) = cfg.repo(id).cloned() else {
            return false;
        };
        let Some(bin) = crate::editors::resolve_default(cfg.settings.editor.as_deref()) else {
            self.update_repo(id, |st| {
                st.last_message = Some("未找到可用的编辑器，请打开仓库手动解决".into());
            });
            return false;
        };

        let files = gitio::unmerged_files(&repo.path);
        let total = files.len();
        for (i, file) in files.iter().enumerate() {
            let fname = short_name(file);
            self.update_repo(id, |st| {
                st.status = Status::Syncing {
                    step: format!("解决 {}/{}：{fname}", i + 1, total),
                };
            });
            match crate::editors::run_merge(&bin, &repo.path, file) {
                Ok(true) => {
                    let _ = gitio::run(&repo.path, &["add", "--", file], Duration::from_secs(15));
                }
                Ok(false) => {
                    let files2 = files.clone();
                    self.update_repo(id, |st| {
                        st.last_message =
                            Some(format!("{fname} 里还有冲突标记，已停止自动解决"));
                        st.status = Status::Conflict { files: files2 };
                    });
                    return false;
                }
                Err(e) => {
                    let files2 = files.clone();
                    self.update_repo(id, |st| {
                        st.last_message = Some(e.clone());
                        st.status = Status::Conflict { files: files2 };
                    });
                    return false;
                }
            }
        }

        self.update_repo(id, |st| {
            st.status = Status::Syncing {
                step: "完成变基".into(),
            };
        });
        match gitio::rebase_continue(&repo.path) {
            Ok(out) if out.ok() => {}
            Ok(out) => {
                let files = gitio::unmerged_files(&repo.path);
                if files.is_empty() {
                    let msg = short_err(&out.stderr);
                    self.update_repo(id, |st| {
                        st.last_message = Some(format!("rebase --continue 失败：{msg}"));
                        st.status = Status::Attention(Attention::Other { message: msg });
                    });
                } else {
                    self.update_repo(id, |st| {
                        st.status = Status::Conflict { files };
                    });
                }
                return false;
            }
            Err(e) => {
                self.update_repo(id, |st| {
                    st.status = Status::Attention(Attention::Other {
                        message: e.to_string(),
                    });
                });
                return false;
            }
        }

        // 变基完成后照常同步（推送）。
        let opts = SyncOptions::for_reason(Reason::Manual);
        let outcome = sync_repo(&repo, &opts, &|p| match p {
            Progress::Step(s) => self.update_repo(id, |st| {
                st.status = Status::Syncing { step: s.into() };
            }),
            Progress::PushStarted => self.update_repo(id, |st| st.pending_push = true),
        });
        let ok = outcome.success;
        self.apply_outcome(id, Reason::Manual, &outcome);
        log_info!("冲突已解决：{id} -> {}", if ok { "已推送" } else { "未完成" });
        ok
    }

    /// 放弃本次拉取。
    fn do_abort(&self, id: &str) {
        let cfg = self.cfg.lock().unwrap().clone();
        let Some(repo) = cfg.repo(id).cloned() else { return };
        let ok = gitio::rebase_abort(&repo.path).map(|o| o.ok()).unwrap_or(false);
        if ok {
            log_info!("已放弃本次拉取：{id}");
            let outcome = sync_repo(
                &repo,
                &SyncOptions {
                    skip_pull: true,
                    ..SyncOptions::for_reason(Reason::Manual)
                },
                &|_| {},
            );
            self.apply_outcome(id, Reason::Manual, &outcome);
        } else {
            self.update_repo(id, |st| {
                st.last_message = Some("放弃拉取失败，请打开仓库手动处理".into());
            });
        }
    }

    /// 切换分支，成功后立刻同步一次：新分支可能落后于远程，切过去就该是最新的。
    fn do_switch(&self, id: &str, target: &str) {
        let lock = repo_lock(&self.locks, id);
        let _guard = lock.lock().unwrap();
        let Some(repo) = self.repo_of(id) else {
            self.forget_removed(id);
            return;
        };
        let began = Instant::now();
        // 日志里记的是 git 眼里的当前分支，不拿台账里可能过时的那个。
        let from = gitio::current_branch(&repo.path).unwrap_or_else(|| "HEAD".into());
        let result = switch_repo(&repo, target, &|p| self.progress(id, p));
        let (ok, message) = if result.switched {
            let mut outcome = sync_repo(
                &repo,
                &SyncOptions::for_reason(Reason::Manual),
                &|p| self.progress(id, p),
            );
            let synced = outcome.success;
            outcome.message = Some(if synced {
                format!("{}，已同步", result.message)
            } else {
                format!(
                    "{}；{}",
                    result.message,
                    outcome
                        .message
                        .clone()
                        .unwrap_or_else(|| outcome.status.label())
                )
            });
            self.apply_outcome(id, Reason::Manual, &outcome);
            if outcome.status.is_conflict() {
                self.notify(Event::Conflict { id: id.into() });
            }
            (synced, outcome.message.unwrap_or_default())
        } else {
            // 仓库还是原来的样子：显示它的实际状态，外加没切换的原因。
            let view = local_view(&repo);
            let status = result.status.unwrap_or_else(|| view.status.clone());
            let message = result.message.clone();
            self.update_repo(id, |st| {
                write_view(st, &view);
                st.status = status.clone();
                st.last_message = Some(message.clone());
            });
            (false, message)
        };
        // 每一次切换都留痕，事后能核对。
        log_info!(
            "切换分支[手动] {}：{from} -> {target}：{message}（{} 毫秒）",
            repo.display_name(),
            began.elapsed().as_millis()
        );
        self.notify(Event::Switched {
            id: id.into(),
            ok,
            message,
        });
    }

    /// 贮藏已跟踪文件的未提交改动。没有可贮藏的改动时不新建贮藏。
    fn do_stash(&self, id: &str) {
        let lock = repo_lock(&self.locks, id);
        let _guard = lock.lock().unwrap();
        let Some(repo) = self.repo_of(id) else {
            self.forget_removed(id);
            return;
        };
        let began = Instant::now();
        let (ok, message) = match gitio::probe(&repo.path) {
            Err(att) => (false, att.text()),
            Ok(info) if !info.tracked_dirty => (true, "没有可贮藏的改动".to_string()),
            Ok(_) => {
                match gitio::stash_push(&repo.path, &format!("GitSync {}", timestamp_text())) {
                    Ok(out) if out.ok() => {
                        (true, "改动已贮藏，可用 git stash pop 恢复".to_string())
                    }
                    Ok(out) => (false, format!("贮藏失败：{}", git_error(&out.stderr))),
                    Err(e) => (false, format!("贮藏失败：{e}")),
                }
            }
        };
        log_info!(
            "贮藏改动[手动] {}：{message}（{} 毫秒）",
            repo.display_name(),
            began.elapsed().as_millis()
        );
        let view = local_view(&repo);
        self.update_repo(id, |st| {
            write_view(st, &view);
            st.last_message = Some(message.clone());
        });
        self.notify(Event::Stashed {
            id: id.into(),
            ok,
            message,
        });
    }

    pub fn resolve_with_editor(&self, id: &str) {
        if self.is_exiting() {
            return;
        }
        self.update_repo(id, |st| {
            st.status = Status::Syncing {
                step: "等待编辑器".into(),
            };
        });
        self.enqueue(Job::Resolve { id: id.into() });
    }

    pub fn abort_pull(&self, id: &str) {
        if self.is_exiting() {
            return;
        }
        self.update_repo(id, |st| {
            st.status = Status::Syncing {
                step: "放弃拉取".into(),
            };
        });
        self.enqueue(Job::AbortPull { id: id.into() });
    }

    /// 切换分支。成功后立刻对该仓库同步一次，结果走 [`Event::Switched`]。
    pub fn switch_branch(&self, id: &str, target: &str) {
        if self.is_exiting() {
            return;
        }
        self.update_repo(id, |st| {
            st.status = Status::Syncing {
                step: "切换分支".into(),
            };
        });
        self.enqueue(Job::Switch {
            id: id.into(),
            target: target.into(),
        });
    }

    /// 贮藏未提交的改动（不含未跟踪的新文件），结果走 [`Event::Stashed`]。
    pub fn stash_changes(&self, id: &str) {
        if self.is_exiting() {
            return;
        }
        self.update_repo(id, |st| {
            st.status = Status::Syncing {
                step: "贮藏改动".into(),
            };
        });
        self.enqueue(Job::Stash { id: id.into() });
    }

    /// 分支菜单用：在后台读一次分支列表，结果走 [`Event::Branches`]。
    pub fn load_branches(&self, id: &str, generation: u64) {
        self.dispatch(Job::Branches {
            id: id.into(),
            generation,
        });
    }

    /// 添加对话框用：在后台探测一个路径。
    pub fn probe_path(&self, path: PathBuf, generation: u64) {
        self.dispatch(Job::Probe { path, generation });
    }

    /// 退出流程中跳过的仓库名（退出窗口显示用）。
    pub fn exit_unresolved(&self) -> Vec<String> {
        self.exit_state.lock().unwrap().unresolved.clone()
    }
}

// ---------------------------------------------------------------------------
// 端到端测试：真实 git，bare 远程。
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gitio::Outcome;
    use std::process::Command;

    struct Fixture {
        root: PathBuf,
        remote: PathBuf,
        work: PathBuf,
    }

    fn git(dir: &Path, args: &[&str]) -> Outcome {
        let out = Command::new("git")
            .args(args)
            .current_dir(dir)
            .env("GIT_TERMINAL_PROMPT", "0")
            .output()
            .expect("git 可用");
        let s = String::from_utf8_lossy(&out.stdout).into_owned();
        let e = String::from_utf8_lossy(&out.stderr).into_owned();
        Outcome {
            code: out.status.code().unwrap_or(-1),
            stdout: s,
            stderr: e,
        }
    }

    fn expect_git(dir: &Path, args: &[&str]) {
        let o = git(dir, args);
        assert!(o.code == 0, "git {args:?} 失败：{}", o.stderr);
    }

    /// 建一个「远程 bare + 已克隆工作区」的夹具，含一个初始提交。
    fn fixture(name: &str) -> Fixture {
        let root = std::env::temp_dir().join(format!("gitsync-e2e-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let remote = root.join("remote.git");
        let work = root.join("work");
        expect_git(&root, &["init", "--bare", &remote.to_string_lossy()]);
        expect_git(&root, &["init", &work.to_string_lossy()]);
        // bare 远程：把默认分支指向 main。
        expect_git(&remote, &["symbolic-ref", "HEAD", "refs/heads/main"]);
        expect_git(&work, &["config", "user.name", "Test"]);
        expect_git(&work, &["config", "user.email", "test@example.com"]);
        expect_git(&work, &["checkout", "-b", "main"]);
        expect_git(
            &work,
            &["remote", "add", "origin", &remote.to_string_lossy()],
        );
        std::fs::write(work.join("a.txt"), "one\n").unwrap();
        expect_git(&work, &["add", "-A"]);
        expect_git(&work, &["commit", "-m", "init"]);
        expect_git(&work, &["push", "--set-upstream", "origin", "main"]);
        Fixture { root, remote, work }
    }

    fn repo_cfg(work: &Path, mode: SyncMode) -> RepoConfig {
        RepoConfig {
            path: work.to_path_buf(),
            mode,
            ..Default::default()
        }
    }

    fn run_sync(repo: &RepoConfig, opts: &SyncOptions) -> SyncOutcome {
        sync_repo(repo, opts, &|_| {})
    }

    #[test]
    fn clean_repo_stays_synced() {
        let f = fixture("clean");
        let cfg = repo_cfg(&f.work, SyncMode::Commit);
        let oc = run_sync(&cfg, &SyncOptions::default());
        assert!(oc.success, "{:?}", oc.message);
        assert_eq!(oc.status, Status::Synced);
        assert!(!oc.pushed && !oc.pulled);
        assert_eq!(oc.message.as_deref(), Some("已是最新"));
        std::fs::remove_dir_all(&f.root).ok();
    }

    #[test]
    fn commit_mode_local_ahead_pushes() {
        let f = fixture("ahead");
        std::fs::write(f.work.join("b.txt"), "local\n").unwrap();
        expect_git(&f.work, &["add", "-A"]);
        expect_git(&f.work, &["commit", "-m", "local work"]);
        let cfg = repo_cfg(&f.work, SyncMode::Commit);
        let oc = run_sync(&cfg, &SyncOptions::default());
        assert!(oc.success, "{:?}", oc.message);
        assert!(oc.pushed);
        // 远程确实收到了。
        let o = git(&f.work, &["ls-remote", "origin", "main"]);
        assert!(o.stdout.contains("refs/heads/main"));
        std::fs::remove_dir_all(&f.root).ok();
    }

    #[test]
    fn commit_mode_remote_ahead_pulls() {
        let f = fixture("behind");
        // 另一个工作区代表另一台机器，推一个提交。
        let other = f.root.join("other");
        expect_git(
            &f.root,
            &["clone", &f.remote.to_string_lossy(), &other.to_string_lossy()],
        );
        expect_git(&other, &["config", "user.name", "Test"]);
        expect_git(&other, &["config", "user.email", "test@example.com"]);
        std::fs::write(other.join("c.txt"), "remote\n").unwrap();
        expect_git(&other, &["add", "-A"]);
        expect_git(&other, &["commit", "-m", "remote work"]);
        expect_git(&other, &["push", "origin", "main"]);

        let cfg = repo_cfg(&f.work, SyncMode::Commit);
        let oc = run_sync(&cfg, &SyncOptions::default());
        assert!(oc.success, "{:?}", oc.message);
        assert!(oc.pulled);
        assert!(f.work.join("c.txt").exists());
        std::fs::remove_dir_all(&f.root).ok();
    }

    #[test]
    fn snapshot_mode_dirty_commits_and_pushes() {
        let f = fixture("snapshot");
        std::fs::write(f.work.join("note.md"), "随手记\n").unwrap();
        let cfg = repo_cfg(&f.work, SyncMode::Snapshot);
        let oc = run_sync(&cfg, &SyncOptions::default());
        assert!(oc.success, "{:?}", oc.message);
        assert!(oc.committed);
        assert!(oc.pushed);
        assert!(!oc.dirty);
        std::fs::remove_dir_all(&f.root).ok();
    }

    #[test]
    fn diverged_conflict_is_detected() {
        let f = fixture("conflict");
        // 远程改 a.txt 第一行；本地也改第一行。
        let other = f.root.join("other");
        expect_git(
            &f.root,
            &["clone", &f.remote.to_string_lossy(), &other.to_string_lossy()],
        );
        expect_git(&other, &["config", "user.name", "Test"]);
        expect_git(&other, &["config", "user.email", "test@example.com"]);
        std::fs::write(other.join("a.txt"), "from remote\n").unwrap();
        expect_git(&other, &["add", "-A"]);
        expect_git(&other, &["commit", "-m", "remote edit"]);
        expect_git(&other, &["push", "origin", "main"]);

        std::fs::write(f.work.join("a.txt"), "from local\n").unwrap();
        expect_git(&f.work, &["add", "-A"]);
        expect_git(&f.work, &["commit", "-m", "local edit"]);

        let cfg = repo_cfg(&f.work, SyncMode::Commit);
        let oc = run_sync(&cfg, &SyncOptions::default());
        assert!(matches!(oc.status, Status::Conflict { ref files } if files.contains(&"a.txt".to_string())));
        // 仓库处于变基中，放弃后恢复。
        assert!(gitio::rebase_in_progress(&f.work));
        let out = gitio::rebase_abort(&f.work);
        assert!(out.map(|o| o.ok()).unwrap_or(false));
        let bytes = std::fs::read(f.work.join("a.txt")).unwrap();
        // 本机 git 可能开启 autocrlf，比较时忽略行尾差异。
        assert_eq!(String::from_utf8_lossy(&bytes).trim_end(), "from local");
        std::fs::remove_dir_all(&f.root).ok();
    }

    /// 另一个克隆往远程推一笔，让 `work` 落后远程。
    fn remote_gets_ahead(f: &Fixture) {
        let other = f.root.join("other");
        expect_git(
            &f.root,
            &["clone", &f.remote.to_string_lossy(), &other.to_string_lossy()],
        );
        expect_git(&other, &["config", "user.name", "Test"]);
        expect_git(&other, &["config", "user.email", "test@example.com"]);
        std::fs::write(other.join("c.txt"), "remote\n").unwrap();
        expect_git(&other, &["add", "-A"]);
        expect_git(&other, &["commit", "-m", "remote work"]);
        expect_git(&other, &["push", "origin", "main"]);
    }

    /// 文件内容（忽略行尾差异：本机 git 可能开启 autocrlf）。
    fn text_of(path: &Path) -> String {
        String::from_utf8_lossy(&std::fs::read(path).unwrap())
            .trim_end()
            .to_string()
    }

    #[test]
    fn commit_mode_dirty_defers_pull() {
        let f = fixture("held");
        remote_gets_ahead(&f);
        // 本地改了已跟踪的文件但没提交：变基会被 git 拒绝，所以暂缓拉取。
        std::fs::write(f.work.join("a.txt"), "local edit\n").unwrap();

        let cfg = repo_cfg(&f.work, SyncMode::Commit);
        let oc = run_sync(&cfg, &SyncOptions::default());
        assert!(matches!(
            oc.status,
            Status::Attention(Attention::HeldDirty)
        ));
        assert!(!oc.pulled);
        assert_eq!(
            text_of(&f.work.join("a.txt")),
            "local edit",
            "不代提交，也不动本地改动"
        );
        std::fs::remove_dir_all(&f.root).ok();
    }

    #[test]
    fn untracked_files_do_not_block_the_pull() {
        // 只有未跟踪的新文件（比如刚写的笔记）时 git 照样能变基，没理由暂缓。
        let f = fixture("untracked");
        remote_gets_ahead(&f);
        std::fs::write(f.work.join("new note.md"), "draft\n").unwrap();

        let cfg = repo_cfg(&f.work, SyncMode::Commit);
        let oc = run_sync(&cfg, &SyncOptions::default());
        assert!(oc.pulled, "{:?}", oc.message);
        assert!(oc.success, "{:?}", oc.message);
        // 没有要推也没有要拉的，只是未提交的改动如实显示出来。
        assert_eq!(oc.status, Status::Dirty);
        assert!(f.work.join("new note.md").exists(), "本地的新文件原样保留");
        assert_eq!(text_of(&f.work.join("new note.md")), "draft");
        assert!(f.work.join("c.txt").exists(), "远程的新提交已拉下来");
        std::fs::remove_dir_all(&f.root).ok();
    }

    #[test]
    fn held_dirty_repo_stays_on_the_schedule() {
        // 暂缓拉取的仓库不能就此退出自动同步：用户提交之后，下一次重试要自己恢复。
        let f = fixture("held-schedule");
        remote_gets_ahead(&f);
        std::fs::write(f.work.join("a.txt"), "local edit\n").unwrap();

        let repo = repo_cfg(&f.work, SyncMode::Commit);
        let id = repo.id();
        let (engine, dir) = engine_with("held-schedule", vec![repo.clone()]);
        engine.sync_one(&id, Reason::Auto);
        wait_until("暂缓拉取", || {
            matches!(
                status_of(&engine, &id),
                Status::Attention(Attention::HeldDirty)
            )
        });
        {
            let st = engine.ledger.lock().unwrap().get(&id).cloned().unwrap();
            assert!(crate::scheduler::eligible(&repo, &st), "仍参与自动同步");
            assert!(st.next_retry.is_some(), "并且排了重试");
        }
        // 用户提交之后，下一次同步恢复正常。
        expect_git(&f.work, &["add", "-A"]);
        expect_git(&f.work, &["commit", "-m", "local edit"]);
        engine.sync_one(&id, Reason::Auto);
        wait_until("提交后恢复", || status_of(&engine, &id) == Status::Synced);
        let _ = std::fs::remove_dir_all(&f.root);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn snapshot_mode_blocks_env_file() {
        let f = fixture("safety");
        std::fs::write(f.work.join(".env"), "SECRET=1\n").unwrap();
        std::fs::write(f.work.join("ok.txt"), "fine\n").unwrap();
        let cfg = repo_cfg(&f.work, SyncMode::Snapshot);
        let oc = run_sync(&cfg, &SyncOptions::default());
        let Status::Attention(Attention::Other { message }) = &oc.status else {
            panic!("应为 Other/Safety 拦截，实际 {:?}", oc.status);
        };
        assert!(message.contains("安全检查"), "{message}");
        // .env 没进历史。
        let o = git(&f.work, &["log", "--oneline"]);
        assert!(!o.stdout.contains("sync:"));
        std::fs::remove_dir_all(&f.root).ok();
    }

    #[test]
    fn missing_path_reports_missing() {
        let cfg = RepoConfig {
            path: PathBuf::from("Z:\\不存在\\repo"),
            ..Default::default()
        };
        let oc = run_sync(&cfg, &SyncOptions::default());
        assert!(matches!(oc.status, Status::Attention(Attention::Missing)));
    }

    #[test]
    fn timestamp_formats() {
        let t = timestamp_text();
        // 2026-xx-xx 之类
        let y: i64 = t[0..4].parse().unwrap();
        assert!((2024..2035).contains(&y));
        assert_eq!(t.len(), 16);
    }

    // ---- 切换分支 ----

    fn switch(cfg: &RepoConfig, target: &str) -> SwitchOutcome {
        switch_repo(cfg, target, &|_| {})
    }

    fn head_branch(work: &Path) -> String {
        git(work, &["rev-parse", "--abbrev-ref", "HEAD"])
            .stdout
            .trim()
            .to_string()
    }

    /// 在 `work` 里建一个带新提交的分支并推到 origin（顺带建好上游），建完留在那个分支上。
    fn add_branch(f: &Fixture, name: &str) {
        expect_git(&f.work, &["checkout", "-q", "-b", name]);
        std::fs::write(f.work.join(format!("{name}.txt")), "work\n").unwrap();
        expect_git(&f.work, &["add", "-A"]);
        expect_git(&f.work, &["commit", "-q", "-m", name]);
        expect_git(&f.work, &["push", "-q", "--set-upstream", "origin", name]);
    }

    /// 某个本地分支的上游（没设上游时为空）。
    fn upstream_of(work: &Path, branch: &str) -> String {
        git(
            work,
            &[
                "for-each-ref",
                "--format=%(upstream:short)",
                &format!("refs/heads/{branch}"),
            ],
        )
        .stdout
        .trim()
        .to_string()
    }

    #[test]
    fn git_error_leads_with_the_reason() {
        let stderr = "error: Your local changes to the following files would be overwritten by checkout:\n\
                      \ta.txt\n\tb.txt\nPlease commit your changes or stash them before you switch branches.\n\
                      Aborting\n";
        assert_eq!(
            git_error(stderr),
            "Your local changes to the following files would be overwritten by checkout：a.txt、b.txt"
        );
        assert_eq!(git_error("fatal: invalid reference: nope\n"), "invalid reference: nope");
        assert_eq!(git_error(""), "");
    }

    #[test]
    fn switch_moves_to_an_existing_branch() {
        let f = fixture("switch");
        add_branch(&f, "topic");
        expect_git(&f.work, &["checkout", "-q", "main"]);
        let cfg = repo_cfg(&f.work, SyncMode::Commit);

        let r = switch(&cfg, "topic");
        assert!(r.switched, "{}", r.message);
        assert_eq!(head_branch(&f.work), "topic");
        assert!(f.work.join("topic.txt").exists(), "工作区已经是目标分支的内容");
        assert_eq!(r.status, None);

        let again = switch(&cfg, "topic");
        assert!(again.switched);
        assert!(again.message.contains("已经在"), "{}", again.message);
        std::fs::remove_dir_all(&f.root).ok();
    }

    #[test]
    fn switch_creates_a_local_branch_from_origin() {
        let f = fixture("switch-remote");
        add_branch(&f, "topic");
        // 远程有、本地没有：这种分支切过去时由 git 新建。
        expect_git(&f.work, &["checkout", "-q", "main"]);
        expect_git(&f.work, &["branch", "-q", "-D", "topic"]);
        expect_git(&f.work, &["fetch", "-q", "origin"]);

        let r = switch(&repo_cfg(&f.work, SyncMode::Commit), "topic");
        assert!(r.switched, "{}", r.message);
        assert_eq!(head_branch(&f.work), "topic");
        assert_eq!(upstream_of(&f.work, "topic"), "origin/topic", "新建的本地分支跟踪 origin/topic");
        std::fs::remove_dir_all(&f.root).ok();
    }

    #[test]
    fn switch_refuses_tracked_changes_but_not_untracked_files() {
        let f = fixture("switch-dirty");
        add_branch(&f, "topic");
        expect_git(&f.work, &["checkout", "-q", "main"]);
        let cfg = repo_cfg(&f.work, SyncMode::Commit);

        // 改到一半的已跟踪文件不能跟着切换跑到别的分支上。
        std::fs::write(f.work.join("a.txt"), "half done\n").unwrap();
        let r = switch(&cfg, "topic");
        assert!(!r.switched);
        assert!(r.message.contains("未提交"), "{}", r.message);
        assert_eq!(r.status, None, "仓库没动，按原来的状态显示");
        assert_eq!(head_branch(&f.work), "main");
        assert_eq!(text_of(&f.work.join("a.txt")), "half done", "改动原样保留");

        // 只有未跟踪的新文件时照常切换，它们留在工作区。
        expect_git(&f.work, &["checkout", "--", "a.txt"]);
        std::fs::write(f.work.join("draft.md"), "draft\n").unwrap();
        let r = switch(&cfg, "topic");
        assert!(r.switched, "{}", r.message);
        assert_eq!(head_branch(&f.work), "topic");
        assert_eq!(text_of(&f.work.join("draft.md")), "draft");
        std::fs::remove_dir_all(&f.root).ok();
    }

    #[test]
    fn snapshot_mode_counts_new_files_as_uncommitted() {
        // 快照模式会把新文件也提交成快照：它们同样不能跟着切换跑到别的分支上。
        let f = fixture("switch-snapshot");
        add_branch(&f, "topic");
        expect_git(&f.work, &["checkout", "-q", "main"]);
        std::fs::write(f.work.join("new note.md"), "draft\n").unwrap();

        let r = switch(&repo_cfg(&f.work, SyncMode::Snapshot), "topic");
        assert!(!r.switched);
        assert!(r.message.contains("未提交"), "{}", r.message);
        assert_eq!(head_branch(&f.work), "main");

        // 提交模式本来就不碰新文件，同样的状态下照常切换。
        let r = switch(&repo_cfg(&f.work, SyncMode::Commit), "topic");
        assert!(r.switched, "{}", r.message);
        assert_eq!(head_branch(&f.work), "topic");
        assert_eq!(text_of(&f.work.join("new note.md")), "draft");
        std::fs::remove_dir_all(&f.root).ok();
    }

    #[test]
    fn switch_stays_put_when_git_refuses() {
        // 目标分支里有同名的未跟踪文件：git 不肯覆盖它，切换整体不做。
        let f = fixture("switch-refuse");
        add_branch(&f, "topic");
        expect_git(&f.work, &["checkout", "-q", "main"]);
        std::fs::write(f.work.join("topic.txt"), "my own copy\n").unwrap();

        let r = switch(&repo_cfg(&f.work, SyncMode::Commit), "topic");
        assert!(!r.switched);
        assert!(
            r.message.contains("topic.txt"),
            "把 git 点名的文件带出来：{}",
            r.message
        );
        assert_eq!(head_branch(&f.work), "main");
        assert_eq!(text_of(&f.work.join("topic.txt")), "my own copy");
        std::fs::remove_dir_all(&f.root).ok();
    }

    #[test]
    fn switch_refuses_during_a_conflict() {
        // 两边改了同一行，拉取后停在冲突里：这时切走会把没解决的变基丢在半路。
        let f = fixture("switch-conflict");
        expect_git(&f.work, &["branch", "topic"]);
        let other = f.root.join("other");
        expect_git(
            &f.root,
            &["clone", &f.remote.to_string_lossy(), &other.to_string_lossy()],
        );
        expect_git(&other, &["config", "user.name", "Test"]);
        expect_git(&other, &["config", "user.email", "test@example.com"]);
        std::fs::write(other.join("a.txt"), "from remote\n").unwrap();
        expect_git(&other, &["add", "-A"]);
        expect_git(&other, &["commit", "-q", "-m", "remote edit"]);
        expect_git(&other, &["push", "-q", "origin", "main"]);
        std::fs::write(f.work.join("a.txt"), "from local\n").unwrap();
        expect_git(&f.work, &["add", "-A"]);
        expect_git(&f.work, &["commit", "-q", "-m", "local edit"]);
        let cfg = repo_cfg(&f.work, SyncMode::Commit);
        assert!(run_sync(&cfg, &SyncOptions::default()).status.is_conflict());

        let r = switch(&cfg, "topic");
        assert!(!r.switched);
        assert!(r.message.contains("冲突"), "{}", r.message);
        assert!(
            matches!(&r.status, Some(Status::Conflict { files }) if files.contains(&"a.txt".to_string())),
            "冲突状态原样显示：{:?}",
            r.status
        );
        // 变基期间 HEAD 是游离的，所以不看分支名：变基没被动过、冲突标记还在原处，就说明人还留在这里。
        assert!(gitio::rebase_in_progress(&f.work), "变基没被动过");
        let text = text_of(&f.work.join("a.txt"));
        assert!(text.contains("<<<<<<<") && text.contains("from local"), "冲突现场保持原样：{text}");
        std::fs::remove_dir_all(&f.root).ok();
    }

    // ---- 引擎级 ----

    fn engine_with(name: &str, repos: Vec<RepoConfig>) -> (Arc<Engine>, PathBuf) {
        let dir = std::env::temp_dir().join(format!("gitsync-eng-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let cfg = Arc::new(Mutex::new(Config {
            repos,
            ..Default::default()
        }));
        let ledger = Arc::new(Mutex::new(Ledger::default()));
        (Engine::start(dir.clone(), cfg, ledger), dir)
    }

    fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(60);
        while !done() {
            assert!(Instant::now() < deadline, "{what}：60 秒内没有完成");
            std::thread::sleep(Duration::from_millis(30));
        }
    }

    fn status_of(engine: &Engine, id: &str) -> Status {
        engine
            .ledger
            .lock()
            .unwrap()
            .get(id)
            .map(|s| s.status.clone())
            .unwrap_or_default()
    }

    fn state_of(engine: &Engine, id: &str) -> RepoState {
        engine
            .ledger
            .lock()
            .unwrap()
            .get(id)
            .cloned()
            .unwrap_or_default()
    }

    /// 收下引擎到目前为止发出的事件，直到其中出现 `done` 要找的那个。
    fn events_until(engine: &Engine, what: &str, mut done: impl FnMut(&[Event]) -> bool) -> Vec<Event> {
        let deadline = Instant::now() + Duration::from_secs(60);
        let mut all = Vec::new();
        while !done(&all) {
            assert!(Instant::now() < deadline, "{what}：60 秒内没有完成");
            all.extend(engine.events.lock().unwrap().try_iter());
            std::thread::sleep(Duration::from_millis(30));
        }
        all
    }

    fn wait_idle(engine: &Engine, id: &str, what: &str) {
        wait_until(what, || {
            !engine.is_busy() && !status_of(engine, id).in_progress()
        });
    }

    #[test]
    fn switch_job_switches_then_syncs() {
        let f = fixture("switch-job");
        add_branch(&f, "topic");
        expect_git(&f.work, &["checkout", "-q", "main"]);
        let repo = repo_cfg(&f.work, SyncMode::Commit);
        let id = repo.id();
        let (engine, dir) = engine_with("switch-job", vec![repo]);

        engine.switch_branch(&id, "topic");
        wait_idle(&engine, &id, "切换并同步完成");
        let st = state_of(&engine, &id);
        assert_eq!(st.branch.as_deref(), Some("topic"));
        assert_eq!(st.status, Status::Synced, "切换后立刻同步了一次");
        assert!(
            st.last_message.as_deref().is_some_and(|m| m.contains("已切换到 topic")),
            "{:?}",
            st.last_message
        );
        assert_eq!(head_branch(&f.work), "topic");

        // 分支菜单读到的列表。
        engine.load_branches(&id, 7);
        let events = events_until(&engine, "分支列表", |evs| {
            evs.iter()
                .any(|e| matches!(e, Event::Branches { generation: 7, .. }))
        });
        assert!(
            events.iter().any(|e| matches!(
                e,
                Event::Switched {
                    ok: true,
                    message,
                    ..
                } if message.contains("已切换到 topic")
            )),
            "{events:?}"
        );
        let menu = events
            .iter()
            .find_map(|e| match e {
                Event::Branches {
                    result: Ok(menu), ..
                } => Some(menu),
                _ => None,
            })
            .expect("应有分支列表事件");
        assert!(!menu.blocked && !menu.can_stash);
        let mut names: Vec<&str> = menu.branches.iter().map(|b| b.name.as_str()).collect();
        names.sort_unstable();
        assert_eq!(names, vec!["main", "topic"]);
        assert_eq!(
            menu.branches
                .iter()
                .find(|b| b.current)
                .map(|b| b.name.as_str()),
            Some("topic")
        );

        let _ = std::fs::remove_dir_all(&f.root);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn dirty_repo_is_refused_until_stashed() {
        let f = fixture("switch-stash");
        add_branch(&f, "topic");
        expect_git(&f.work, &["checkout", "-q", "main"]);
        let repo = repo_cfg(&f.work, SyncMode::Commit);
        let id = repo.id();
        let (engine, dir) = engine_with("switch-stash", vec![repo]);
        std::fs::write(f.work.join("a.txt"), "half done\n").unwrap();

        // 有未提交的改动：引擎再查一遍，拒绝切换，仓库不能停在「正在切换分支…」。
        engine.switch_branch(&id, "topic");
        wait_idle(&engine, &id, "拒绝切换");
        assert_eq!(head_branch(&f.work), "main");
        let st = state_of(&engine, &id);
        assert_eq!(st.status, Status::Dirty, "按实际状态显示");
        assert!(
            st.last_message
                .as_deref()
                .is_some_and(|m| m.contains("未提交")),
            "{:?}",
            st.last_message
        );

        engine.load_branches(&id, 1);
        let events = events_until(&engine, "分支列表", |evs| {
            evs.iter()
                .any(|e| matches!(e, Event::Branches { generation: 1, .. }))
        });
        assert!(events.iter().any(
            |e| matches!(e, Event::Switched { ok: false, .. }),
        ), "{events:?}");
        assert!(
            events.iter().any(|e| matches!(
                e,
                Event::Branches {
                    result: Ok(BranchMenu {
                        blocked: true,
                        can_stash: true,
                        ..
                    }),
                    ..
                }
            )),
            "菜单据此禁用分支项、只留贮藏：{events:?}"
        );

        engine.stash_changes(&id);
        wait_idle(&engine, &id, "贮藏完成");
        assert_eq!(text_of(&f.work.join("a.txt")), "one", "改动进了贮藏");
        let st = state_of(&engine, &id);
        assert!(!st.dirty);
        assert_eq!(st.status, Status::Synced);
        let list = git(&f.work, &["stash", "list"]);
        assert!(list.stdout.contains("GitSync"), "{}", list.stdout);

        engine.switch_branch(&id, "topic");
        wait_idle(&engine, &id, "贮藏后切换");
        assert_eq!(head_branch(&f.work), "topic");
        assert_eq!(state_of(&engine, &id).status, Status::Synced);
        let events = events_until(&engine, "贮藏与切换的结果", |evs| {
            evs.iter().any(|e| matches!(e, Event::Switched { ok: true, .. }))
        });
        assert!(
            events
                .iter()
                .any(|e| matches!(e, Event::Stashed { ok: true, .. })),
            "{events:?}"
        );

        let _ = std::fs::remove_dir_all(&f.root);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn add_repo_updates_memory_and_disk_and_sync_completes() {
        // 回归：曾经只写了磁盘、没写回内存配置，列表不显示新仓库，
        // 同步任务找不到仓库被丢弃，状态永远停在「排队」。
        let f = fixture("engine-add");
        let (engine, dir) = engine_with("add", Vec::new());
        let id = engine.add_repo(repo_cfg(&f.work, SyncMode::Commit)).unwrap();
        assert!(
            engine.cfg.lock().unwrap().repo(&id).is_some(),
            "内存配置应立刻包含新仓库"
        );
        assert!(
            crate::config::load(&dir).repo(&id).is_some(),
            "磁盘配置应包含新仓库"
        );
        assert!(engine.add_repo(repo_cfg(&f.work, SyncMode::Commit)).is_err());

        engine.sync_one(&id, Reason::Manual);
        wait_until("同步完成", || {
            !engine.is_busy() && !status_of(&engine, &id).in_progress()
        });
        assert_eq!(status_of(&engine, &id), Status::Synced, "同步后不应停留在排队");
        assert_eq!(engine.cfg.lock().unwrap().repos.len(), 1);
        let _ = std::fs::remove_dir_all(&f.root);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn remove_repo_clears_config_and_ledger() {
        let f = fixture("engine-remove");
        let repo = repo_cfg(&f.work, SyncMode::Commit);
        let id = repo.id();
        let (engine, dir) = engine_with("remove", vec![repo]);
        engine.update_repo(&id, |_| {});
        assert!(engine.ledger.lock().unwrap().get(&id).is_some());
        engine.remove_repo(&id);
        assert!(engine.cfg.lock().unwrap().repos.is_empty());
        assert!(engine.ledger.lock().unwrap().get(&id).is_none());
        assert!(crate::config::load(&dir).repos.is_empty());
        let _ = std::fs::remove_dir_all(&f.root);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn settings_update_is_visible_without_restart() {
        let (engine, dir) = engine_with("settings", Vec::new());
        engine.update_config(|cfg| cfg.settings.interval_minutes = 1);
        assert_eq!(engine.cfg.lock().unwrap().settings.interval_minutes, 1);
        assert_eq!(crate::config::load(&dir).settings.interval_minutes, 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reconcile_resets_stale_syncing_and_refreshes() {
        let f = fixture("engine-reconcine");
        let id = repo_cfg(&f.work, SyncMode::Commit).id();
        let (engine, dir) = engine_with("reconcine", vec![repo_cfg(&f.work, SyncMode::Commit)]);
        // 模拟上次运行被强杀：台账里留着「排队」，还有一个已移除仓库的残留。
        engine.update_repo(&id, |st| {
            st.status = Status::Syncing {
                step: "排队".into(),
            }
        });
        engine.update_repo("z:\\gone", |st| st.status = Status::Synced);
        engine.reconcile();
        assert!(matches!(status_of(&engine, &id), Status::Checking));
        assert!(engine.ledger.lock().unwrap().get("z:\\gone").is_none());
        wait_until("本地状态刷新", || status_of(&engine, &id) != Status::Checking);
        assert_eq!(status_of(&engine, &id), Status::Synced);
        let _ = std::fs::remove_dir_all(&f.root);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_crashing_sync_does_not_take_the_worker_down() {
        // 同步线程里出了内部错误：工作线程不能死（那之后所有任务都会被静默丢弃），
        // 仓库也不能卡在「同步中」（那调度器会一直跳过它）。
        let f = fixture("engine-crash");
        let repo = repo_cfg(&f.work, SyncMode::Commit);
        let id = repo.id();
        let (engine, dir) = engine_with("engine-crash", vec![repo]);
        engine.update_repo(&id, |st| {
            st.status = Status::Syncing {
                step: "推送".into(),
            }
        });
        engine.enqueue(Job::Boom {
            id: id.clone(),
            as_refresh: false,
        });
        // 复位 → 重新探测本地状态 → 已同步；并且排了稍后的重试。
        wait_until("崩溃后复位", || status_of(&engine, &id) == Status::Synced);
        assert_eq!(
            engine.active_count(),
            0,
            "崩溃的任务要销账，否则退出流程会一直等"
        );
        assert!(
            engine
                .ledger
                .lock()
                .unwrap()
                .get(&id)
                .unwrap()
                .next_retry
                .is_some(),
            "崩溃后应当排一次重试"
        );
        // 工作线程还活着：之后的同步照常完成。
        engine.sync_one(&id, Reason::Manual);
        wait_until("崩溃后的下一次同步", || {
            engine
                .ledger
                .lock()
                .unwrap()
                .get(&id)
                .unwrap()
                .last_sync
                .is_some()
        });
        assert_eq!(engine.active_count(), 0);
        let _ = std::fs::remove_dir_all(&f.root);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_crashing_refresh_shows_the_error_instead_of_spinning() {
        let f = fixture("engine-crash-refresh");
        let repo = repo_cfg(&f.work, SyncMode::Commit);
        let id = repo.id();
        let (engine, dir) = engine_with("engine-crash-refresh", vec![repo]);
        engine.update_repo(&id, |st| st.status = Status::Checking);
        engine.dispatch(Job::Boom {
            id: id.clone(),
            as_refresh: true,
        });
        wait_until("崩溃后显示错误", || {
            matches!(
                status_of(&engine, &id),
                Status::Attention(Attention::Other { .. })
            )
        });
        assert!(
            status_of(&engine, &id).blocks_auto(),
            "内部错误要让人看见，不能悄悄继续自动同步"
        );
        let _ = std::fs::remove_dir_all(&f.root);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn local_view_reflects_dirty_and_ahead() {
        let f = fixture("engine-view");
        let repo = repo_cfg(&f.work, SyncMode::Commit);
        assert_eq!(local_view(&repo).status, Status::Synced);
        std::fs::write(f.work.join("n.txt"), "x\n").unwrap();
        let view = local_view(&repo);
        assert_eq!(view.status, Status::Dirty);
        assert!(view.dirty);
        expect_git(&f.work, &["add", "-A"]);
        expect_git(&f.work, &["commit", "-m", "local"]);
        assert!(matches!(local_view(&repo).status, Status::Ahead { n: 1 }));
        let _ = std::fs::remove_dir_all(&f.root);
    }

    /// 实时跑调度器 `secs` 秒（间隔 3 秒），记下每次同步完成的时刻（last_sync 精确到秒），
    /// 然后关掉自动同步、等在途的那次做完，返回（启动时刻，完成时刻，最终状态）。
    fn run_scheduler_live(
        engine: &Arc<Engine>,
        id: &str,
        boot_delay: u64,
        secs: u64,
    ) -> (u64, Vec<u64>, Status) {
        let started = crate::state::now();
        crate::scheduler::spawn_with(
            Arc::clone(engine),
            crate::scheduler::Timing {
                boot_delay,
                tick: Duration::from_millis(100),
                interval_override: Some(3),
            },
        );
        let mut finished_at: Vec<u64> = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(secs);
        while Instant::now() < deadline {
            let last = engine
                .ledger
                .lock()
                .unwrap()
                .get(id)
                .and_then(|s| s.last_sync);
            if let Some(t) = last {
                if finished_at.last() != Some(&t) {
                    finished_at.push(t);
                }
            }
            std::thread::sleep(Duration::from_millis(40));
        }
        eprintln!(
            "调度器实测（登录延迟 {boot_delay} 秒，启动于 {started}）：每次同步完成的时刻（unix 秒）{finished_at:?}"
        );

        // 观察够了就关掉自动同步，等正在进行的最后一次做完，再读终态。
        // （不能在观察窗口一结束就读：那时下一次同步很可能正好在进行中。）
        engine.update_config(|c| c.settings.auto_sync = false);
        let settle = Instant::now() + Duration::from_secs(20);
        loop {
            let status = status_of(engine, id);
            if !status.in_progress() {
                return (started, finished_at, status);
            }
            assert!(
                Instant::now() < settle,
                "关闭自动同步后同步仍未结束：{status:?}"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// 相邻两次同步应当相隔约 3 秒。间隔从上一次「完成」起算，而机器忙的时候（比如整套测试
    /// 并行跑、CPU 被占满）一次同步本身就要一两秒，所以完成的时刻会落到 +3、+7、+11 秒，
    /// 间隔放宽到 7 秒。真要是调度器坏了，间隔会是十几秒甚至根本没有。
    fn expect_cadence(finished_at: &[u64], min_count: usize) {
        assert!(
            finished_at.len() >= min_count,
            "应至少同步 {min_count} 次（间隔 3 秒），实际完成于：{finished_at:?}"
        );
        for pair in finished_at.windows(2) {
            let gap = pair[1].saturating_sub(pair[0]);
            assert!(
                (1..=7).contains(&gap),
                "相邻两次同步应相隔约 3 秒：{finished_at:?}"
            );
        }
    }

    #[test]
    fn scheduler_syncs_at_the_configured_interval() {
        // 用 3 秒的间隔实时跑调度器约 18 秒：登录后立刻一次，之后大约每 3 秒一次。
        // 窗口留足余量：CPU 被占满时一次同步要 2 秒、两次完成之间接近 5 秒，这样也能看到 3 次；
        // 平时是 5 到 6 次。
        let f = fixture("scheduler");
        let repo = repo_cfg(&f.work, SyncMode::Commit);
        let id = repo.id();
        let (engine, dir) = engine_with("scheduler", vec![repo]);
        let (_, finished_at, status) = run_scheduler_live(&engine, &id, 0, 18);
        expect_cadence(&finished_at, 3);
        assert_eq!(status, Status::Synced);
        let _ = std::fs::remove_dir_all(&f.root);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn scheduler_waits_out_the_login_delay() {
        // 登录后的首次同步要等网络就绪：启动后的 2 秒内不该有任何同步，哪怕仓库从没同步过。
        // 这个场景要检验的是「先等、再照常同步」，所以观察 15 秒、至少看到 2 次完成即可；
        // 节奏本身由上一个测试把关。
        let f = fixture("scheduler-boot");
        let repo = repo_cfg(&f.work, SyncMode::Commit);
        let id = repo.id();
        let (engine, dir) = engine_with("scheduler-boot", vec![repo]);
        let (started, finished_at, status) = run_scheduler_live(&engine, &id, 2, 15);
        expect_cadence(&finished_at, 2);
        assert!(
            finished_at[0] >= started + 2,
            "登录延迟结束前不该同步：启动于 {started}，首次完成于 {}",
            finished_at[0]
        );
        assert_eq!(status, Status::Synced);
        let _ = std::fs::remove_dir_all(&f.root);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn refresh_does_not_clobber_a_sync_in_progress() {
        // 启动对账的刷新要跑几百毫秒的 git status；期间如果同步已经开始，
        // 刷新写回时不能盖掉「同步中」，否则调度器会以为它又到期了，重复排一次。
        let view = LocalView {
            status: Status::Dirty,
            branch: Some("main".into()),
            ahead: 0,
            behind: 1,
            dirty: true,
        };
        let mut syncing = crate::state::RepoState {
            status: Status::Syncing {
                step: "排队".into(),
            },
            ..Default::default()
        };
        apply_view(&mut syncing, &view);
        assert!(matches!(syncing.status, Status::Syncing { .. }));
        assert!(!syncing.dirty, "同步中的仓库不应被写入本地视图");
        assert_eq!(syncing.behind, 0);

        let mut idle = crate::state::RepoState::default();
        apply_view(&mut idle, &view);
        assert_eq!(idle.status, Status::Dirty);
        assert!(idle.dirty);
        assert_eq!(idle.behind, 1);
        assert_eq!(idle.branch.as_deref(), Some("main"));
    }

    #[test]
    fn resolve_conflict_then_continue_rebase_pushes() {
        // 「冲突 → 在编辑器里解决 → rebase --continue → 推送」中除编辑器之外的步骤，
        // 确认非交互环境下 continue 不会被提交信息编辑器卡住。
        let f = fixture("resolve");
        let other = f.root.join("other");
        expect_git(
            &f.root,
            &["clone", &f.remote.to_string_lossy(), &other.to_string_lossy()],
        );
        expect_git(&other, &["config", "user.name", "Test"]);
        expect_git(&other, &["config", "user.email", "test@example.com"]);
        std::fs::write(other.join("a.txt"), "from remote\n").unwrap();
        expect_git(&other, &["add", "-A"]);
        expect_git(&other, &["commit", "-m", "remote edit"]);
        expect_git(&other, &["push", "origin", "main"]);
        std::fs::write(f.work.join("a.txt"), "from local\n").unwrap();
        expect_git(&f.work, &["add", "-A"]);
        expect_git(&f.work, &["commit", "-m", "local edit"]);

        let cfg = repo_cfg(&f.work, SyncMode::Commit);
        let oc = run_sync(&cfg, &SyncOptions::default());
        assert!(oc.status.is_conflict(), "应先产生冲突：{:?}", oc.status);
        assert!(gitio::has_conflict_markers(&f.work, "a.txt"));

        // 用户在编辑器里解决：写入合并结果并暂存。
        std::fs::write(f.work.join("a.txt"), "merged\n").unwrap();
        expect_git(&f.work, &["add", "a.txt"]);
        let cont = gitio::rebase_continue(&f.work).expect("continue 不应超时");
        assert!(cont.ok(), "rebase --continue 失败：{}", cont.stderr);
        assert!(!gitio::rebase_in_progress(&f.work));

        let oc = run_sync(&cfg, &SyncOptions::default());
        assert!(oc.success, "{:?}", oc.message);
        assert!(oc.pushed);
        let remote_head = git(&f.work, &["ls-remote", "origin", "main"])
            .stdout
            .split('\t')
            .next()
            .unwrap_or("")
            .to_string();
        let local_head = git(&f.work, &["rev-parse", "HEAD"]).stdout.trim().to_string();
        assert_eq!(remote_head, local_head, "远程应与本地一致");
        let _ = std::fs::remove_dir_all(&f.root);
    }
}
