//! git CLI 封装。
//!
//! 调用系统的 git.exe（与终端、IDE 里同一套配置、凭据与身份）。
//!
//! 默认严格非交互：关闭 stdin、禁止凭据弹窗、带超时，超时即杀进程。
//! 用户手动触发的同步传 `interactive = true`，允许凭据管理器弹窗（首次登录时需要），
//! 其余约束不变。

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use crate::state::Attention;

const T_SHORT: Duration = Duration::from_secs(10);
const T_STATUS: Duration = Duration::from_secs(30);
const T_LOCAL: Duration = Duration::from_secs(60);
const T_NET: Duration = Duration::from_secs(120);
/// 切换分支：大仓库检出整个工作区。
const T_SWITCH: Duration = Duration::from_secs(120);

/// git 命令执行结果。
#[derive(Debug, Clone)]
pub struct Outcome {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

impl Outcome {
    pub fn ok(&self) -> bool {
        self.code == 0
    }
}

#[derive(Debug)]
pub enum Fail {
    /// 找不到 git.exe。
    NoGit,
    /// 启动失败。
    Spawn(String),
    /// 超时被杀。
    Timeout(Duration),
}

impl std::fmt::Display for Fail {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Fail::NoGit => write!(f, "找不到 git.exe，请安装 Git for Windows"),
            Fail::Spawn(e) => write!(f, "无法启动 git：{e}"),
            Fail::Timeout(t) => write!(f, "git 命令超时（{} 秒）", t.as_secs()),
        }
    }
}

/// 定位 git.exe：环境变量 → 常见安装位置（`cmd\git.exe` 是官方启动器，会配好环境）→ PATH → 注册表。
fn git_exe() -> PathBuf {
    static CACHE: OnceLock<PathBuf> = OnceLock::new();
    if let Some(p) = std::env::var_os("GITSYNC_GIT") {
        return PathBuf::from(p);
    }
    CACHE.get_or_init(discover_git).clone()
}

const GIT_SUBDIRS: &[&str] = &["cmd", "bin", "mingw64\\bin", "ucrt64\\bin"];

fn git_under(root: &Path) -> Option<PathBuf> {
    GIT_SUBDIRS
        .iter()
        .map(|sub| root.join(sub).join("git.exe"))
        .find(|p| p.is_file())
}

fn discover_git() -> PathBuf {
    // 1) 常见安装位置。优先官方启动器 cmd\git.exe：它会为子进程备好 ssh、凭据管理器的路径。
    let mut roots: Vec<PathBuf> = Vec::new();
    for (var, tail) in [
        ("ProgramFiles", "Git"),
        ("ProgramW6432", "Git"),
        ("ProgramFiles(x86)", "Git"),
        ("LOCALAPPDATA", "Programs\\Git"),
    ] {
        if let Some(v) = std::env::var_os(var) {
            let root = PathBuf::from(v).join(tail);
            if !roots.contains(&root) {
                roots.push(root);
            }
        }
    }
    for root in &roots {
        if let Some(p) = git_under(root) {
            return p;
        }
    }
    // 2) PATH。
    if let Some(path) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path) {
            let candidate = dir.join("git.exe");
            if candidate.is_file() {
                return candidate;
            }
        }
    }
    // 3) 注册表里记录的安装路径。
    let mut reg = Command::new("reg.exe");
    crate::process::no_console(&mut reg);
    if let Ok(out) = reg
        .args(["query", r"HKLM\SOFTWARE\GitForWindows", "/v", "InstallPath"])
        .stdin(Stdio::null())
        .output()
    {
        for line in String::from_utf8_lossy(&out.stdout).lines() {
            if let Some(i) = line.find("REG_SZ") {
                if let Some(p) = git_under(Path::new(line[i + 6..].trim())) {
                    return p;
                }
            }
        }
    }
    // 交给系统。
    PathBuf::from("git.exe")
}

/// 运行一条 git 命令，严格非交互。
pub fn run(repo: &Path, args: &[&str], timeout: Duration) -> Result<Outcome, Fail> {
    run_opts(repo, args, timeout, false)
}

/// 运行一条 git 命令，允许凭据管理器弹窗（用户手动触发时用）。
pub fn run_interactive(repo: &Path, args: &[&str], timeout: Duration) -> Result<Outcome, Fail> {
    run_opts(repo, args, timeout, true)
}

fn run_opts(repo: &Path, args: &[&str], timeout: Duration, interactive: bool) -> Result<Outcome, Fail> {
    let mut cmd = Command::new(git_exe());
    // 没有控制台的界面程序启动 git 会闪出一个黑色窗口，每次调用都会。
    crate::process::no_console(&mut cmd);
    cmd.args(args)
        .current_dir(repo)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        // 永不等待终端输入，也永不弹出提交信息编辑器。
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_EDITOR", "true")
        .env("EDITOR", "true");
    if !interactive {
        cmd.env("GCM_INTERACTIVE", "never")
            .env("GIT_ASKPASS", "")
            .env("SSH_ASKPASS", "")
            .env("SSH_ASKPASS_REQUIRE", "never");
    }

    let mut child = cmd.spawn().map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            Fail::NoGit
        } else {
            Fail::Spawn(e.to_string())
        }
    })?;

    // 两个管道都读完再等退出，避免管道写满死锁。
    let mut stdout_pipe = child.stdout.take();
    let mut stderr_pipe = child.stderr.take();
    let out_handle = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(p) = stdout_pipe.as_mut() {
            let _ = p.read_to_end(&mut buf);
        }
        buf
    });
    let err_handle = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(p) = stderr_pipe.as_mut() {
            let _ = p.read_to_end(&mut buf);
        }
        buf
    });

    let deadline = Instant::now() + timeout;
    let code = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status.code().unwrap_or(-1),
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = out_handle.join();
                    let _ = err_handle.join();
                    return Err(Fail::Timeout(timeout));
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = out_handle.join();
                let _ = err_handle.join();
                return Err(Fail::Spawn(e.to_string()));
            }
        }
    };

    let stdout = out_handle.join().unwrap_or_default();
    let stderr = err_handle.join().unwrap_or_default();
    Ok(Outcome {
        code,
        stdout: decode(&stdout),
        stderr: decode(&stderr),
    })
}

/// git 输出按 UTF-8 解码；遇到非法字节（例如 GBK 路径）时退回损失式转换，不让整条命令失败。
fn decode(bytes: &[u8]) -> String {
    match std::str::from_utf8(bytes) {
        Ok(s) => s.to_string(),
        Err(_) => String::from_utf8_lossy(bytes).into_owned(),
    }
}

fn format_stderr(out: &Outcome) -> String {
    let s = out.stderr.trim();
    if s.is_empty() {
        out.stdout.trim().to_string()
    } else {
        s.to_string()
    }
}

/// 把 stderr 的一句话截短，供界面展示。
pub fn short_err(stderr: &str) -> String {
    let line = stderr.trim().lines().last().unwrap_or("");
    line.chars().take(200).collect()
}

/// 从 stderr 归类错误。
pub fn classify(stderr: &str) -> Attention {
    let s = stderr.to_lowercase();
    let auth = [
        "authentication fail",
        "permission denied (publickey",
        "could not read from remote repository",
        "could not read username",
        "could not read password",
        "invalid username or password",
        "http 401",
        "http 403",
        "403 forbidden",
        "terminal prompts disabled",
        "user cancelled",
    ];
    let offline = [
        "could not resolve host",
        "timed out",
        "connection refused",
        "connection reset",
        "unable to access",
        "network is unreachable",
        "ssl",
        "tls",
        "proxy",
    ];
    if auth.iter().any(|k| s.contains(k)) {
        Attention::Auth
    } else if offline.iter().any(|k| s.contains(k)) {
        Attention::Offline
    } else {
        Attention::Other {
            message: short_err(stderr),
        }
    }
}

pub fn fail_to_attention(f: Fail) -> Attention {
    match f {
        Fail::Timeout(_) => Attention::Timeout,
        Fail::NoGit => Attention::NoGit,
        Fail::Spawn(e) => Attention::Other { message: e },
    }
}

/// 仓库探测信息：一次 `status` 得到的本地视图（不联网）。
#[derive(Debug, Clone, Default)]
pub struct RepoInfo {
    pub branch: Option<String>,
    pub upstream: Option<String>,
    /// 还没有任何提交。
    pub unborn: bool,
    pub ahead: u32,
    pub behind: u32,
    pub dirty_files: Vec<String>,
    /// 其中已跟踪的文件有未提交改动——git 会因此拒绝变基。
    /// 只有未跟踪的新文件时不算，它们不挡拉取。
    pub tracked_dirty: bool,
    pub unmerged: Vec<String>,
}

/// 探测：是 git 仓库吗？当前状态如何？
pub fn probe(repo: &Path) -> Result<RepoInfo, Attention> {
    if !repo.exists() {
        return Err(Attention::Missing);
    }
    if !repo.is_dir() {
        return Err(Attention::NotRepo);
    }
    let top = run(repo, &["rev-parse", "--show-toplevel"], T_SHORT).map_err(fail_to_attention)?;
    if !top.ok() {
        let text = format_stderr(&top);
        return Err(if text.to_lowercase().contains("not a git repository") {
            Attention::NotRepo
        } else {
            Attention::Other {
                message: short_err(&text),
            }
        });
    }

    let out = run(
        repo,
        &["status", "--porcelain=v1", "-b", "--untracked-files=all"],
        T_STATUS,
    )
    .map_err(fail_to_attention)?;
    if !out.ok() {
        return Err(Attention::Other {
            message: short_err(&format_stderr(&out)),
        });
    }

    let mut info = RepoInfo::default();
    for line in out.stdout.lines() {
        if let Some(head) = line.strip_prefix("## ") {
            parse_branch_head(head, &mut info);
        } else if line.len() >= 3 {
            let (xy, rest) = line.split_at(2);
            let file = rest.trim().to_string();
            if xy.contains('U') || xy == "AA" || xy == "DD" {
                info.unmerged.push(file);
            } else {
                // 未跟踪的条目状态码是 `??`；其余都是已跟踪文件的改动。
                info.tracked_dirty |= xy != "??";
                info.dirty_files.push(file);
            }
        }
    }
    Ok(info)
}

/// 解析 `## main...origin/main [ahead 1, behind 2]`。
fn parse_branch_head(head: &str, info: &mut RepoInfo) {
    let main_part = head.split(" [").next().unwrap_or(head).trim();
    if let Some(branch) = main_part.strip_prefix("No commits yet on ") {
        info.branch = Some(branch.trim().to_string());
        info.unborn = true;
        return;
    }
    if main_part.starts_with("HEAD") {
        // `HEAD (no branch)`：游离头指针。
        info.branch = None;
        return;
    }
    let mut parts = main_part.splitn(2, "...");
    let branch = parts.next().unwrap_or("").trim().to_string();
    info.branch = Some(branch);
    let bracket = head.find('[').map(|l| head[l + 1..].strip_suffix(']').unwrap_or(""));
    let gone = bracket.is_some_and(|b| b.contains("gone"));
    match (parts.next(), gone) {
        (Some(up), false) => {
            info.upstream = Some(up.trim().to_string());
            if let Some(b) = bracket {
                for seg in b.split(',') {
                    if let Some(n) = seg.trim().strip_prefix("ahead ") {
                        info.ahead = n.parse().unwrap_or(0);
                    } else if let Some(n) = seg.trim().strip_prefix("behind ") {
                        info.behind = n.parse().unwrap_or(0);
                    }
                }
            }
        }
        _ => info.upstream = None,
    }
}

fn git_path_exists(repo: &Path, sub: &str) -> bool {
    match run(repo, &["rev-parse", "--git-path", sub], T_SHORT) {
        // `--git-path` 在不属于仓库的目录里也会成功返回一个相对路径，退出码不可靠。
        Ok(out) if out.ok() && out.stderr.trim().is_empty() => {
            let p = out.stdout.trim();
            !p.is_empty() && repo.join(p).exists()
        }
        _ => false,
    }
}

/// 是否有进行中的变基（兼容 worktree：通过 --git-path 解析真实路径）。
pub fn rebase_in_progress(repo: &Path) -> bool {
    git_path_exists(repo, "rebase-merge") || git_path_exists(repo, "rebase-apply")
}

/// index.lock 是否被占用。
pub fn index_locked(repo: &Path) -> bool {
    git_path_exists(repo, "index.lock")
}

/// 是否配置了提交身份（repo → global 链）。
pub fn has_identity(repo: &Path) -> bool {
    let name = run(repo, &["config", "user.name"], T_SHORT)
        .map(|o| o.ok() && !o.stdout.trim().is_empty())
        .unwrap_or(false);
    let email = run(repo, &["config", "user.email"], T_SHORT)
        .map(|o| o.ok() && !o.stdout.trim().is_empty())
        .unwrap_or(false);
    name && email
}

/// 是否已有提交（HEAD 可解析）。
pub fn has_commits(repo: &Path) -> bool {
    run(
        repo,
        &["rev-parse", "--verify", "--quiet", "HEAD"],
        T_SHORT,
    )
    .map(|o| o.ok())
    .unwrap_or(false)
}

/// 当前分支名；游离头指针时为 None。
pub fn current_branch(repo: &Path) -> Option<String> {
    let out = run(repo, &["rev-parse", "--abbrev-ref", "HEAD"], T_SHORT).ok()?;
    let b = out.stdout.trim();
    (out.ok() && b != "HEAD" && !b.is_empty()).then(|| b.to_string())
}

/// 一个可以切换过去的分支（读本地引用得到，不联网）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Branch {
    pub name: String,
    /// 当前所在的分支。
    pub current: bool,
    /// 只在 origin 上有、本地还没有的分支。切过去时 git 会新建同名本地分支并跟踪它。
    pub remote_only: bool,
}

/// 本地分支，加上 origin 上还没有本地分支的远程分支，各自按最近的提交在前。
pub fn branches(repo: &Path) -> Result<Vec<Branch>, Attention> {
    // 排序交给 git：两组引用在同一次输出里按提交时间排好，分开收拢后各自还是那个顺序。
    let out = run(
        repo,
        &[
            "for-each-ref",
            "--sort=-committerdate",
            "--format=%(refname)%00%(HEAD)",
            "refs/heads",
            "refs/remotes/origin",
        ],
        T_STATUS,
    )
    .map_err(fail_to_attention)?;
    if !out.ok() {
        return Err(Attention::Other {
            message: short_err(&out.stderr),
        });
    }
    Ok(parse_refs(&out.stdout))
}

/// 解析 [`branches`] 那条命令的输出：每行是「完整引用名、NUL、`*` 或空格」，`*` 标记当前分支。
fn parse_refs(stdout: &str) -> Vec<Branch> {
    let mut locals: Vec<Branch> = Vec::new();
    let mut remotes: Vec<Branch> = Vec::new();
    for line in stdout.lines().filter(|l| !l.is_empty()) {
        let (reference, marker) = line.split_once('\0').unwrap_or((line, ""));
        let current = marker.contains('*');
        if let Some(name) = reference.strip_prefix("refs/heads/") {
            locals.push(Branch {
                name: name.to_string(),
                current,
                remote_only: false,
            });
        } else if let Some(name) = reference.strip_prefix("refs/remotes/origin/") {
            // origin/HEAD 只是指向默认分支的别名，不是一个分支。
            if !name.is_empty() && name != "HEAD" {
                remotes.push(Branch {
                    name: name.to_string(),
                    current,
                    remote_only: true,
                });
            }
        }
    }
    // 已有同名本地分支的远程分支不单列，切换用的是本地那个。
    remotes.retain(|r| !locals.iter().any(|l| l.name == r.name));
    locals.extend(remotes);
    locals
}

/// 切换分支。目标只在 origin 上有时，git 会新建同名本地分支并跟踪它。
/// 大仓库检出要时间，所以不按普通的本地命令算超时。
pub fn switch_branch(repo: &Path, branch: &str) -> Result<Outcome, Fail> {
    run(repo, &["switch", branch], T_SWITCH)
}

/// 贮藏已跟踪文件的未提交改动（不含未跟踪的新文件）。没有可贮藏的改动时也成功返回。
pub fn stash_push(repo: &Path, message: &str) -> Result<Outcome, Fail> {
    run(repo, &["stash", "push", "-m", message], T_LOCAL)
}

/// origin 的 URL（没有 origin 时为 None）。
pub fn remote_url(repo: &Path, remote: &str) -> Option<String> {
    let out = run(repo, &["remote", "get-url", remote], T_SHORT).ok()?;
    (out.ok() && !out.stdout.trim().is_empty()).then(|| out.stdout.trim().to_string())
}

/// 远程是否存在某分支。
pub fn remote_has_branch(repo: &Path, remote: &str, branch: &str, interactive: bool) -> bool {
    let out = if interactive {
        run_interactive(repo, &["ls-remote", "--heads", "--exit-code", remote, branch], T_NET)
    } else {
        run(repo, &["ls-remote", "--heads", "--exit-code", remote, branch], T_NET)
    };
    out.map(|o| o.ok()).unwrap_or(false)
}

pub fn fetch(repo: &Path, remote: &str, interactive: bool) -> Result<Outcome, Fail> {
    net(
        repo,
        &["fetch", "--prune", remote],
        T_NET,
        interactive,
    )
}

/// 变基式拉取。
pub fn pull_rebase(
    repo: &Path,
    remote: &str,
    branch: &str,
    interactive: bool,
) -> Result<Outcome, Fail> {
    net(
        repo,
        &["pull", "--rebase", remote, branch],
        T_NET,
        interactive,
    )
}

fn net(repo: &Path, args: &[&str], timeout: Duration, interactive: bool) -> Result<Outcome, Fail> {
    if interactive {
        run_interactive(repo, args, timeout)
    } else {
        run(repo, args, timeout)
    }
}

pub fn add_all(repo: &Path) -> Result<Outcome, Fail> {
    run(repo, &["add", "-A"], T_LOCAL)
}

pub fn commit(repo: &Path, message: &str) -> Result<Outcome, Fail> {
    run(repo, &["commit", "-m", message], T_LOCAL)
}

/// 推送当前分支。
pub fn push(
    repo: &Path,
    remote: &str,
    branch: &str,
    timeout: Duration,
    interactive: bool,
) -> Result<Outcome, Fail> {
    net(
        repo,
        &["push", remote, &format!("HEAD:refs/heads/{branch}")],
        timeout,
        interactive,
    )
}

/// 首次推送并建立上游。
pub fn push_set_upstream(
    repo: &Path,
    remote: &str,
    branch: &str,
    timeout: Duration,
    interactive: bool,
) -> Result<Outcome, Fail> {
    net(
        repo,
        &[
            "push",
            "--set-upstream",
            remote,
            &format!("HEAD:refs/heads/{branch}"),
        ],
        timeout,
        interactive,
    )
}

pub fn set_upstream(repo: &Path, remote: &str, branch: &str) -> Result<Outcome, Fail> {
    run(
        repo,
        &["branch", "--set-upstream-to", &format!("{remote}/{branch}")],
        T_SHORT,
    )
}

pub fn rebase_continue(repo: &Path) -> Result<Outcome, Fail> {
    run(repo, &["rebase", "--continue"], T_LOCAL)
}

pub fn rebase_abort(repo: &Path) -> Result<Outcome, Fail> {
    run(repo, &["rebase", "--abort"], T_LOCAL)
}

/// 已暂存（将进入提交）的文件。
pub fn staged_files(repo: &Path) -> Vec<String> {
    run(repo, &["diff", "--cached", "--name-only"], T_STATUS)
        .map(|o| o.stdout.lines().map(str::to_string).collect())
        .unwrap_or_default()
}

/// 未合并（冲突）的文件。
pub fn unmerged_files(repo: &Path) -> Vec<String> {
    run(
        repo,
        &["diff", "--name-only", "--diff-filter=U"],
        T_STATUS,
    )
    .map(|o| o.stdout.lines().map(str::to_string).collect())
    .unwrap_or_default()
}

/// 文件内容是否还含冲突标记。
pub fn has_conflict_markers(repo: &Path, file: &str) -> bool {
    let path = repo.join(file);
    std::fs::read(&path).map_or(false, |bytes| {
        // 只扫描文本特征，二进制文件按无标记处理（不误报）。
        if bytes.contains(&0u8) {
            return false;
        }
        let text = String::from_utf8_lossy(&bytes);
        text.lines()
            .any(|l| l.starts_with("<<<<<<< ") || l.starts_with(">>>>>>> ") || l.starts_with("======="))
    })
}

/// 清洗用户输入或拖拽得到的路径：去空白、去成对引号（资源管理器「复制文件地址」带引号）、
/// 去末尾分隔符。
pub fn clean_path_input(raw: &str) -> PathBuf {
    let mut s = raw.trim();
    if s.len() >= 2 {
        let b = s.as_bytes();
        let quoted = (b[0] == b'"' && b[b.len() - 1] == b'"')
            || (b[0] == b'\'' && b[b.len() - 1] == b'\'');
        if quoted {
            s = s[1..s.len() - 1].trim();
        }
    }
    let s = s.strip_prefix(r"\\?\").unwrap_or(s);
    // 只去掉非根路径的末尾分隔符（`D:\`、`\\server\share\` 要保留）。
    let trimmed = s.trim_end_matches(['\\', '/']);
    let is_drive_root = trimmed.len() == 2 && trimmed.ends_with(':');
    let path = if trimmed.is_empty() || is_drive_root { s } else { trimmed };
    PathBuf::from(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_head_variants() {
        let mut info = RepoInfo::default();
        parse_branch_head("main...origin/main [ahead 3, behind 1]", &mut info);
        assert_eq!(info.branch.as_deref(), Some("main"));
        assert_eq!(info.upstream.as_deref(), Some("origin/main"));
        assert_eq!(info.ahead, 3);
        assert_eq!(info.behind, 1);
        assert!(!info.unborn);

        let mut info = RepoInfo::default();
        parse_branch_head("feature/x", &mut info);
        assert_eq!(info.branch.as_deref(), Some("feature/x"));
        assert_eq!(info.upstream, None);

        let mut info = RepoInfo::default();
        parse_branch_head("No commits yet on main", &mut info);
        assert_eq!(info.branch.as_deref(), Some("main"));
        assert!(info.unborn);

        let mut info = RepoInfo::default();
        parse_branch_head("HEAD (no branch)", &mut info);
        assert_eq!(info.branch, None, "游离头指针没有分支名");

        let mut info = RepoInfo::default();
        parse_branch_head("main...origin/main [gone]", &mut info);
        assert_eq!(info.branch.as_deref(), Some("main"));
        assert_eq!(info.upstream, None, "上游已删除视为没有上游");
    }

    #[test]
    fn parse_refs_keeps_order_and_splits_remote_only() {
        // for-each-ref 的原始输出：两组引用混在一起按提交时间排好。
        let out = "refs/heads/feature/login\0*\n\
                   refs/remotes/origin/topic\0 \n\
                   refs/heads/main\0 \n\
                   refs/remotes/origin/HEAD\0 \n\
                   refs/remotes/origin/main\0 \n";
        let names: Vec<(String, bool, bool)> = parse_refs(out)
            .into_iter()
            .map(|b| (b.name, b.current, b.remote_only))
            .collect();
        assert_eq!(
            names,
            vec![
                ("feature/login".into(), true, false),
                ("main".into(), false, false),
                ("topic".into(), false, true),
            ],
            "本地分支在前并保持时间顺序；origin/HEAD 和已有本地分支的 origin/main 不单列"
        );
        assert!(parse_refs("").is_empty());
    }

    /// 建一个带初始提交的仓库，所有测试身份写在仓库自己的配置里。
    fn scratch_repo(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("gitsync-io-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        for args in [
            &["init", "-q"][..],
            &["config", "user.name", "Test"],
            &["config", "user.email", "test@example.com"],
            &["checkout", "-q", "-b", "main"],
        ] {
            let out = run(&dir, args, T_SHORT).unwrap();
            assert!(out.ok(), "{args:?}: {}", out.stderr);
        }
        std::fs::write(dir.join("a.txt"), "one\n").unwrap();
        assert!(run(&dir, &["add", "-A"], T_SHORT).unwrap().ok());
        assert!(run(&dir, &["commit", "-q", "-m", "init"], T_SHORT).unwrap().ok());
        dir
    }

    #[test]
    fn branches_switch_and_stash_work_on_a_real_repo() {
        let dir = scratch_repo("branches");
        for args in [
            &["checkout", "-q", "-b", "topic"][..],
            &["commit", "-q", "--allow-empty", "-m", "topic"],
            &["checkout", "-q", "main"],
        ] {
            assert!(run(&dir, args, T_SHORT).unwrap().ok());
        }

        let listed = branches(&dir).unwrap();
        let mut names: Vec<&str> = listed.iter().map(|b| b.name.as_str()).collect();
        names.sort_unstable();
        assert_eq!(names, vec!["main", "topic"]);
        // 两个提交在同一秒里，谁在前不算数；当前标记要准。
        fn current_of(list: &[Branch]) -> &str {
            list.iter()
                .find(|b| b.current)
                .map(|b| b.name.as_str())
                .unwrap_or_default()
        }
        assert_eq!(current_of(&listed), "main");

        assert!(switch_branch(&dir, "topic").unwrap().ok());
        assert_eq!(current_branch(&dir).as_deref(), Some("topic"));
        assert_eq!(current_of(&branches(&dir).unwrap()), "topic", "当前标记跟着切换走");

        std::fs::write(dir.join("a.txt"), "changed\n").unwrap();
        std::fs::write(dir.join("new.txt"), "untracked\n").unwrap();
        assert!(probe(&dir).unwrap().tracked_dirty);
        assert!(stash_push(&dir, "GitSync 测试").unwrap().ok());
        let after = probe(&dir).unwrap();
        assert!(!after.tracked_dirty, "贮藏后已跟踪的改动不在工作区了");
        assert_eq!(after.dirty_files, vec!["new.txt"], "未跟踪的新文件留在原地");
        let list = run(&dir, &["stash", "list"], T_SHORT).unwrap();
        assert!(list.stdout.contains("GitSync 测试"), "{}", list.stdout);

        // 没有可贮藏的改动时 git 也返回成功，只是不新建贮藏。
        assert!(stash_push(&dir, "再来一次").unwrap().ok());
        let list = run(&dir, &["stash", "list"], T_SHORT).unwrap();
        assert_eq!(list.stdout.lines().count(), 1);

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn classify_errors() {
        assert!(matches!(
            classify("fatal: Authentication failed for 'https://github.com/x/y'"),
            Attention::Auth
        ));
        assert!(matches!(
            classify("fatal: could not read Username for 'https://github.com': terminal prompts disabled"),
            Attention::Auth
        ));
        assert!(matches!(
            classify("fatal: unable to access 'https://...': Could not resolve host: github.com"),
            Attention::Offline
        ));
        assert!(matches!(
            classify("fatal: some random failure"),
            Attention::Other { .. }
        ));
    }

    #[test]
    fn clean_path_handles_quotes_and_slashes() {
        assert_eq!(
            clean_path_input(r#""C:\Users\me\Notes""#),
            PathBuf::from(r"C:\Users\me\Notes")
        );
        assert_eq!(
            clean_path_input("  D:\\Projects\\gitsync\\  "),
            PathBuf::from(r"D:\Projects\gitsync")
        );
        assert_eq!(clean_path_input("D:\\"), PathBuf::from("D:\\"));
        assert_eq!(clean_path_input(r"\\server\share\"), PathBuf::from(r"\\server\share"));
        assert_eq!(clean_path_input(""), PathBuf::from(""));
    }

    #[test]
    fn git_discovery_finds_something_usable() {
        let tmp = std::env::temp_dir().join(format!("gitsync-git-{}", std::process::id()));
        std::fs::create_dir_all(&tmp).unwrap();
        let out = run(&tmp, &["--version"], T_SHORT).expect("git 应可用");
        assert!(out.ok(), "{}", out.stderr);
        assert!(out.stdout.contains("git version"));
        std::fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn probe_rejects_non_repo() {
        let tmp = std::env::temp_dir().join(format!("gitsync-probe-{}", std::process::id()));
        std::fs::create_dir_all(&tmp).unwrap();
        let err = probe(&tmp).unwrap_err();
        assert!(matches!(err, Attention::NotRepo));
        assert!(matches!(
            probe(&tmp.join("nope")),
            Err(Attention::Missing)
        ));
        std::fs::remove_dir_all(&tmp).ok();
    }
}
