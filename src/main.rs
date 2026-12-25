//! GitSync —— 托盘常驻的本地/GitHub 多仓库同步工具。
//!
//! 开机（登录）拉取、退出/关机推送、冲突时调用编辑器解决。

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod autostart;
mod config;
mod editors;
mod engine;
mod gitio;
mod log;
mod process;
mod scheduler;
#[cfg(windows)]
mod session_hook;
mod state;

use std::sync::{Arc, Mutex};

use cpui::Options;

fn main() -> Result<(), cpui::Error> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "--version") {
        println!("gitsync {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    let autostart_launch = args.iter().any(|a| a == "--autostart");

    // 单实例：二次启动把参数交给首个实例并退出。
    let app_id = app::app_id();
    let instance = match cpui_desktop::SingleInstance::acquire(&app_id) {
        Ok(cpui_desktop::Acquired::Held(i)) => Some(i),
        Ok(cpui_desktop::Acquired::Forwarded) => return Ok(()),
        Err(e) => {
            eprintln!("gitsync: 单实例检测失败（继续启动）：{e}");
            None
        }
    };

    let dir = config::config_dir();
    log::init(dir.join("logs"));
    crate::log_info!(
        "GitSync {} 启动{}",
        env!("CARGO_PKG_VERSION"),
        if autostart_launch { "（自启动）" } else { "" }
    );

    let cfg = Arc::new(Mutex::new(config::load(&dir)));
    let ledger = Arc::new(Mutex::new(state::load(&dir)));

    // 开机补推：崩溃/断电留下的 pending_push。
    {
        let l = ledger.lock().unwrap();
        let pending = l.repos.values().filter(|s| s.pending_push).count();
        if pending > 0 {
            crate::log_info!("发现 {pending} 个仓库有待补推，将在启动后处理");
        }
    }

    let engine = engine::Engine::start(dir.clone(), cfg.clone(), ledger.clone());
    // 对账：清掉已移除仓库的残留、复位上次被中断的「同步中」，并刷新本地状态。
    engine.reconcile();
    scheduler::spawn(engine.clone());
    #[cfg(windows)]
    session_hook::spawn(engine.clone());

    // 设置与注册表的自启动状态保持一致。
    autostart::sync_with_settings(cfg.lock().unwrap().settings.autostart);

    let editors = editors::detect_all();
    crate::log_info!(
        "检测到编辑器：{}",
        if editors.is_empty() {
            "无（将用资源管理器）".to_string()
        } else {
            editors.iter().map(|b| b.name).collect::<Vec<_>>().join("、")
        }
    );

    cpui::run_in_background(
        Options::new("GitSync").locale(cpui::Locale::zh_cn()),
        app::GitSyncApp::new(instance, engine, editors, autostart_launch),
    )
}
