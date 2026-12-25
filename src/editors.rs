//! 编辑器检测与调用：冲突解决时按 `git mergetool` 约定逐文件调起三方合并；
//! 平时用编辑器打开仓库或文件。

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MergeKind {
    /// `winc -w -m <current> <incoming> <base> <result>`
    Winc,
    /// `<bin> --wait --merge <remote> <local> <base> <merged>`
    VsCodeLike,
}

#[derive(Debug, Clone)]
pub struct EditorBin {
    pub id: &'static str,
    pub name: &'static str,
    pub path: PathBuf,
    /// 通过 cmd /c 间接启动的 .cmd / .bat 包装器。
    pub needs_cmd: bool,
    pub merge: Option<MergeKind>,
}

impl EditorBin {
    /// 构造启动命令（自动处理 .cmd 包装器）。
    fn command(&self, args: &[String]) -> Command {
        let mut c = if self.needs_cmd {
            let mut c = Command::new("cmd.exe");
            c.arg("/c").arg(&self.path).args(args);
            c
        } else {
            let mut c = Command::new(&self.path);
            c.args(args);
            c
        };
        // 编辑器本身是界面程序，但 .cmd 包装器要先经过 cmd.exe：别让控制台窗口闪出来。
        crate::process::no_console(&mut c);
        c
    }
}

/// 候选注册表：按优先级排列。(id, 显示名, 可执行文件路径候选, 合并方式)
const CANDIDATES: &[(&str, &str, &[&str], Option<MergeKind>)] = &[
    (
        "winc",
        "Winc",
        &[
            r"%LOCALAPPDATA%\Programs\Winc\winc.exe",
            r"%LOCALAPPDATA%\Programs\winc\winc.exe",
        ],
        Some(MergeKind::Winc),
    ),
    (
        "code",
        "VS Code",
        &[
            r"%LOCALAPPDATA%\Programs\Microsoft VS Code\bin\code.cmd",
            r"C:\Program Files\Microsoft VS Code\bin\code.cmd",
        ],
        Some(MergeKind::VsCodeLike),
    ),
    (
        "cursor",
        "Cursor",
        &[
            r"%LOCALAPPDATA%\Programs\cursor\Cursor.exe",
            r"%LOCALAPPDATA%\Programs\Cursor\Cursor.exe",
        ],
        Some(MergeKind::VsCodeLike),
    ),
    (
        "windsurf",
        "Windsurf",
        &[
            r"%LOCALAPPDATA%\Programs\Windsurf\Windsurf.exe",
            r"%LOCALAPPDATA%\Programs\windsurf\Windsurf.exe",
        ],
        Some(MergeKind::VsCodeLike),
    ),
    (
        "zed",
        "Zed",
        &[
            r"%LOCALAPPDATA%\Programs\Zed\zed.exe",
            r"%LOCALAPPDATA%\Programs\zed\zed.exe",
        ],
        None,
    ),
    (
        "qoder",
        "Qoder",
        &[r"%LOCALAPPDATA%\Programs\Qoder CN\Qoder CN.exe"],
        // VS Code 系分支，但 --merge 参数未逐家核实，v1 只做打开。
        None,
    ),
    (
        "sublime",
        "Sublime Text",
        &[
            r"C:\Program Files\Sublime Text\sublime_text.exe",
            r"%LOCALAPPDATA%\Programs\Sublime Text\sublime_text.exe",
        ],
        None,
    ),
];

fn expand(p: &str) -> PathBuf {
    if let Some(rest) = p.strip_prefix("%LOCALAPPDATA%") {
        if let Some(base) = std::env::var_os("LOCALAPPDATA") {
            return PathBuf::from(base).join(rest.trim_start_matches('\\'));
        }
    }
    PathBuf::from(p)
}

/// 在 PATH 里找命令（尝试 .exe / .cmd / .bat / 原名）。
fn find_in_path(base: &str) -> Option<(PathBuf, bool)> {
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        for (name, needs_cmd) in [
            (format!("{base}.exe"), false),
            (format!("{base}.cmd"), true),
            (format!("{base}.bat"), true),
            (base.to_string(), base.contains('.')),
        ] {
            let candidate = dir.join(&name);
            if candidate.is_file() {
                return Some((candidate, needs_cmd));
            }
        }
    }
    None
}

/// 检测所有已安装的编辑器（按 CANDIDATES 优先级）。
pub fn detect_all() -> Vec<EditorBin> {
    let mut found = Vec::new();
    for (id, name, paths, merge) in CANDIDATES {
        let mut bin = None;
        for spec in *paths {
            let p = expand(spec);
            if p.is_file() {
                let needs_cmd = p.extension().is_some_and(|e| e == "cmd" || e == "bat");
                bin = Some(EditorBin {
                    id,
                    name,
                    path: p,
                    needs_cmd,
                    merge: *merge,
                });
                break;
            }
        }
        if bin.is_none() {
            let lookup = match *id {
                "code" => Some("code"),
                "cursor" => Some("cursor"),
                "windsurf" => Some("windsurf"),
                "zed" => Some("zed"),
                "winc" => Some("winc"),
                _ => None,
            };
            if let Some(base) = lookup {
                if let Some((p, needs_cmd)) = find_in_path(base) {
                    bin = Some(EditorBin {
                        id,
                        name,
                        path: p,
                        needs_cmd,
                        merge: *merge,
                    });
                }
            }
        }
        if let Some(b) = bin {
            found.push(b);
        }
    }
    found
}

/// 解析默认编辑器：设置里指定的优先，否则按检测顺序。
pub fn resolve_default(settings_editor: Option<&str>) -> Option<EditorBin> {
    let all = detect_all();
    if let Some(id) = settings_editor {
        if let Some(b) = all.iter().find(|b| b.id == id) {
            return Some(b.clone());
        }
    }
    all.first().cloned()
}

/// 导出 index 中某个冲突 stage 的文件内容。stage：1=base 2=ours 3=theirs。
fn export_stage(repo: &Path, file: &str, stage: u32, dest: &Path) -> Result<bool, String> {
    let spec = format!(":{stage}:{file}");
    match crate::gitio::run(repo, &["show", &spec], std::time::Duration::from_secs(15)) {
        Ok(out) if out.ok() => {
            std::fs::create_dir_all(dest.parent().unwrap_or(repo))
                .map_err(|e| format!("无法创建临时目录：{e}"))?;
            std::fs::write(dest, out.stdout.as_bytes())
                .map_err(|e| format!("写入临时文件失败：{e}"))?;
            Ok(true)
        }
        // 该 stage 不存在（例如 add/add 冲突没有 base）。
        Ok(_) => Ok(false),
        Err(e) => Err(e.to_string()),
    }
}

/// 用编辑器打开文件（不等待）。
#[allow(dead_code)] // 冲突文件单开入口，下个里程碑接上
pub fn open_file(bin: Option<&EditorBin>, file: &Path) -> Result<(), String> {
    if let Some(bin) = bin {
        let arg = file.to_string_lossy().into_owned();
        bin.command(&[arg])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("启动 {} 失败：{e}", bin.name))?;
        Ok(())
    } else {
        open_in_explorer(file)
    }
}

/// 打开文件夹（优先编辑器，退回资源管理器）。
pub fn open_folder(bin: Option<&EditorBin>, dir: &Path) -> Result<(), String> {
    if let Some(bin) = bin {
        let arg = dir.to_string_lossy().into_owned();
        bin.command(&[arg])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("启动 {} 失败：{e}", bin.name))?;
        Ok(())
    } else {
        open_in_explorer(dir)
    }
}

pub fn open_in_explorer(path: &Path) -> Result<(), String> {
    Command::new("explorer.exe")
        .arg(path)
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("打开资源管理器失败：{e}"))
}

/// 调起三方合并并阻塞等待编辑器关闭。返回 Ok(true) = 结果文件无冲突标记。
///
/// mergetool 约定（变基场景）：LOCAL=ours（正在变基的提交），
/// REMOTE=theirs（被变基到的上游），BASE=共同祖先，MERGED=工作区结果文件。
pub fn run_merge(bin: &EditorBin, repo: &Path, file: &str) -> Result<bool, String> {
    let local = repo.join(".gitsync-merge-local");
    let remote = repo.join(".gitsync-merge-remote");
    let base = repo.join(".gitsync-merge-base");
    let merged = repo.join(file);

    let ours = export_stage(repo, file, 2, &local)?;
    let theirs = export_stage(repo, file, 3, &remote)?;
    if !ours && !theirs {
        return Err("index 里找不到冲突双方的内容".into());
    }
    let has_base = export_stage(repo, file, 1, &base)?;
    if !has_base {
        std::fs::write(&base, b"").map_err(|e| format!("写入临时文件失败：{e}"))?;
    }

    let s = |p: &Path| p.to_string_lossy().into_owned();
    let args: Vec<String> = match bin.merge {
        Some(MergeKind::Winc) => vec![
            "-w".into(),
            "-m".into(),
            s(&local),
            s(&remote),
            s(&base),
            s(&merged),
        ],
        Some(MergeKind::VsCodeLike) => vec![
            "--wait".into(),
            "--merge".into(),
            s(&remote),
            s(&local),
            s(&base),
            s(&merged),
        ],
        None => {
            cleanup_merge_temp(&local, &remote, &base);
            return Err(format!("{} 不支持三方合并，请打开仓库手动解决", bin.name));
        }
    };

    let mut cmd = bin.command(&args);
    cmd.current_dir(repo).stdin(Stdio::null()).stdout(Stdio::null());
    let status = cmd
        .status()
        .map_err(|e| {
            cleanup_merge_temp(&local, &remote, &base);
            format!("启动 {} 失败：{e}", bin.name)
        })?;
    cleanup_merge_temp(&local, &remote, &base);

    if !status.success() {
        return Err(format!("{} 异常退出（{:?}）", bin.name, status.code()));
    }

    Ok(!crate::gitio::has_conflict_markers(repo, file))
}

fn cleanup_merge_temp(local: &Path, remote: &Path, base: &Path) {
    let _ = std::fs::remove_file(local);
    let _ = std::fs::remove_file(remote);
    let _ = std::fs::remove_file(base);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detection_runs_and_finds_winc_here() {
        let all = detect_all();
        // 这台机器装了 Winc。
        assert!(all.iter().any(|b| b.id == "winc"), "应检测到 Winc：{:?}", all.iter().map(|b| b.id).collect::<Vec<_>>());
        let winc = all.iter().find(|b| b.id == "winc").unwrap();
        assert_eq!(winc.merge, Some(MergeKind::Winc));
        assert!(!winc.needs_cmd);
    }

    #[test]
    fn resolve_default_prefers_setting() {
        let b = resolve_default(Some("nonexistent-editor"));
        // 设置里 id 无效 → 落回第一个检测到的。
        assert!(b.is_some());
    }
}
