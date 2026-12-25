//! 启动子进程时的公共设置。
//!
//! release 构建的 GitSync 是没有控制台的界面程序。Windows 上这样的程序去启动 git.exe、
//! reg.exe 这类控制台程序时，系统会给每个子进程新开一个黑色窗口——定时同步每次要调好几回
//! git，于是窗口不停地闪。所以凡是启动控制台程序，一律加 CREATE_NO_WINDOW：子进程照常
//! 有控制台、照常读写，它自己再启动的 ssh、凭据管理器也跟着不弹窗，只是没有窗口。

use std::process::Command;

/// 让控制台子进程不显示窗口。对界面程序（如 explorer.exe）没有影响。
pub fn no_console(cmd: &mut Command) -> &mut Command {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // CREATE_NO_WINDOW
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(not(windows))]
    {
        let _ = cmd;
    }
    cmd
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    /// 让一个真实的控制台程序（PowerShell）报告自己有没有控制台窗口、窗口是否可见。
    /// 返回 `none` / `hidden` / `visible`；`quiet` 为 true 时走 [`no_console`]。
    fn console_window_of(quiet: bool) -> String {
        let script = std::env::temp_dir().join(format!(
            "gitsync-console-probe-{}-{quiet}.ps1",
            std::process::id()
        ));
        std::fs::write(
            &script,
            r#"
Add-Type -Namespace Win32 -Name Native -MemberDefinition @'
[System.Runtime.InteropServices.DllImport("kernel32.dll")]
public static extern System.IntPtr GetConsoleWindow();
[System.Runtime.InteropServices.DllImport("user32.dll")]
public static extern bool IsWindowVisible(System.IntPtr hWnd);
'@
$h = [Win32.Native]::GetConsoleWindow()
if ($h -eq [IntPtr]::Zero) { 'none' }
elseif ([Win32.Native]::IsWindowVisible($h)) { 'visible' }
else { 'hidden' }
"#,
        )
        .unwrap();
        let mut cmd = Command::new("powershell.exe");
        if quiet {
            no_console(&mut cmd);
        }
        let out = cmd
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-ExecutionPolicy",
                "Bypass",
                "-File",
            ])
            .arg(&script)
            .stdin(std::process::Stdio::null())
            .output()
            .expect("启动 powershell.exe");
        let _ = std::fs::remove_file(&script);
        assert!(
            out.status.success(),
            "探测脚本运行失败：{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    #[test]
    fn console_children_get_no_visible_window() {
        // 对照组：不加标志时子进程一定有控制台窗口（继承测试进程的，或者新开的）。
        let control = console_window_of(false);
        assert_ne!(control, "none", "不加标志的子进程应该有控制台窗口");
        // 加了标志：可以有隐藏的控制台，但绝不能有看得见的窗口。
        let quiet = console_window_of(true);
        eprintln!("子进程的控制台窗口：不加标志 {control:?}，加 CREATE_NO_WINDOW {quiet:?}");
        assert_ne!(
            quiet, "visible",
            "加了 CREATE_NO_WINDOW 的子进程不该有看得见的控制台窗口"
        );
    }
}
