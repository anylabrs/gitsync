//! 活动日志（logs\gitsync.log），超过 1 MB 轮转为 .1。

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

const MAX_SIZE: u64 = 1024 * 1024;

static FILE: OnceLock<Mutex<Option<PathBuf>>> = OnceLock::new();

fn slot() -> &'static Mutex<Option<PathBuf>> {
    FILE.get_or_init(|| Mutex::new(None))
}

pub fn init(dir: PathBuf) {
    let _ = fs::create_dir_all(&dir);
    *slot().lock().unwrap() = Some(dir.join("gitsync.log"));
}

pub fn write(level: &str, message: &str) {
    let Ok(guard) = slot().lock() else { return };
    let Some(path) = guard.as_ref() else { return };
    // 轮转
    if let Ok(meta) = fs::metadata(path) {
        if meta.len() > MAX_SIZE {
            let old = path.with_extension("log.1");
            let _ = fs::rename(path, old);
        }
    }
    let ts = crate::state::now();
    let line = format!("[{ts}] [{level}] {message}\n");
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(path) {
        let _ = f.write_all(line.as_bytes());
    }
    #[cfg(debug_assertions)]
    eprintln!("[{level}] {message}");
}

#[macro_export]
macro_rules! log_info {
    ($($arg:tt)*) => { $crate::log::write("info", &format!($($arg)*)) };
}

#[macro_export]
macro_rules! log_warn {
    ($($arg:tt)*) => { $crate::log::write("warn", &format!($($arg)*)) };
}

#[macro_export]
macro_rules! log_error {
    ($($arg:tt)*) => { $crate::log::write("error", &format!($($arg)*)) };
}

/// 供模块内直接调用的便捷函数。
pub fn warn(message: &str) {
    write("warn", message);
}
