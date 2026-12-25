//! 开机自启动：HKCU\Software\Microsoft\Windows\CurrentVersion\Run。
//! 用户级注册，无需管理员。通过 reg.exe 操作，避免引入注册表 API 依赖。

use std::io;
use std::process::{Command, Output, Stdio};

const RUN_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";
const VALUE_NAME: &str = "GitSync";

/// 跑一条 reg.exe 命令。不显示窗口：release 版的 GitSync 没有控制台，不管的话它会闪出来。
fn reg(args: &[&str]) -> io::Result<Output> {
    let mut cmd = Command::new("reg.exe");
    crate::process::no_console(&mut cmd);
    cmd.args(args).stdin(Stdio::null()).output()
}

/// 当前是否已注册自启动。
pub fn enabled() -> bool {
    reg(&["query", RUN_KEY, "/v", VALUE_NAME])
        .map(|out| String::from_utf8_lossy(&out.stdout).contains(VALUE_NAME))
        .unwrap_or(false)
}

/// 写入或移除自启动项。exe 路径带引号，附加 --autostart。
/// 幂等：状态已经一致时什么都不做，所以每次保存设置都可以调用。
pub fn set(on: bool) -> io::Result<()> {
    if on == enabled() {
        return Ok(());
    }
    if on {
        let exe = std::env::current_exe()
            .map_err(|e| io::Error::other(format!("无法定位自身：{e}")))?;
        let data = format!("\"{}\" --autostart", exe.display());
        let out = reg(&["add", RUN_KEY, "/v", VALUE_NAME, "/t", "REG_SZ", "/d", &data, "/f"])?;
        if !out.status.success() {
            return Err(io::Error::other(format!(
                "reg add 失败：{}",
                String::from_utf8_lossy(&out.stderr).trim()
            )));
        }
        crate::log_info!("已注册开机自启动：{data}");
    } else {
        let out = reg(&["delete", RUN_KEY, "/v", VALUE_NAME, "/f"])?;
        if !out.status.success() {
            return Err(io::Error::other(format!(
                "reg delete 失败：{}",
                String::from_utf8_lossy(&out.stderr).trim()
            )));
        }
        crate::log_info!("已移除开机自启动");
    }
    Ok(())
}

/// 修正：设置里的开关与实际注册状态不一致时，以设置为准。
pub fn sync_with_settings(want: bool) {
    if enabled() != want {
        let _ = set(want);
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn query_runs() {
        // 不断言结果（机器上可能注册了也可能没有），只要求不 panic。
        let _ = super::enabled();
    }
}
