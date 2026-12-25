//! 关机/注销钩子（仅 Windows）。
//!
//! CPUI 依赖的 winit 不处理会话结束消息，这里自建一个 message-only
//! 隐藏窗口接收 WM_QUERYENDSESSION / WM_ENDSESSION：
//! 系统默认只给每个应用约 5 秒，因此预算 4 秒：先做所有本地快照提交
//! （改动进了 git 历史就不会丢），再用剩余预算尽力并行推送；
//! 没推完的写台账 pending_push，下次开机必补。

#![cfg(windows)]

use std::sync::Arc;
use std::sync::OnceLock;
use std::time::Duration;

use crate::engine::Engine;

const WM_QUERYENDSESSION: u32 = 0x0011;
const WM_ENDSESSION: u32 = 0x0016;
/// 预算：系统默认约 5 秒，留 1 秒余量。
const SAVE_BUDGET: Duration = Duration::from_secs(4);

static ENGINE: OnceLock<Arc<Engine>> = OnceLock::new();

type WndProc = unsafe extern "system" fn(hwnd: isize, msg: u32, wparam: usize, lparam: isize) -> isize;

#[repr(C)]
struct WndClassW {
    style: u32,
    lpfn_wnd_proc: WndProc,
    cb_cls_extra: i32,
    cb_wnd_extra: i32,
    h_instance: isize,
    h_icon: isize,
    h_cursor: isize,
    h_br_background: isize,
    lpsz_menu_name: *const u16,
    lpsz_class_name: *const u16,
}

#[repr(C)]
struct Msg {
    hwnd: isize,
    message: u32,
    wparam: usize,
    lparam: isize,
    time: u32,
    pt: [i32; 2],
}

unsafe extern "system" {
    fn GetModuleHandleW(name: *const u16) -> isize;
    fn RegisterClassW(cls: *const WndClassW) -> u16;
    fn CreateWindowExW(
        ex_style: u32,
        class: *const u16,
        name: *const u16,
        style: u32,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        parent: isize,
        menu: isize,
        instance: isize,
        param: *mut core::ffi::c_void,
    ) -> isize;
    fn GetMessageW(msg: *mut Msg, hwnd: isize, min: u32, max: u32) -> i32;
    fn TranslateMessage(msg: *const Msg) -> i32;
    fn DispatchMessageW(msg: *const Msg) -> isize;
    fn DefWindowProcW(hwnd: isize, msg: u32, wparam: usize, lparam: isize) -> isize;
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

unsafe extern "system" fn wnd_proc(
    hwnd: isize,
    msg: u32,
    wparam: usize,
    lparam: isize,
) -> isize {
    unsafe {
        match msg {
            WM_QUERYENDSESSION => {
                crate::log_info!("收到 QUERYENDSESSION：同意关机，准备保存");
                1 // 允许
            }
            WM_ENDSESSION => {
                if wparam != 0 {
                    crate::log_info!("收到 ENDSESSION：执行最后保存（预算 4 秒）");
                    if let Some(engine) = ENGINE.get() {
                        let t0 = std::time::Instant::now();
                        let (committed, pushed, pending) = engine.session_save(SAVE_BUDGET);
                        crate::log_info!(
                            "关机保存完成（{}ms）：提交快照 {committed}，推送 {pushed}，待下次开机补推 {pending}",
                            t0.elapsed().as_millis()
                        );
                    }
                }
                0
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }
}

/// 启动会话钩子线程。engine 被 Arc 持有，进程存续期间有效。
pub fn spawn(engine: Arc<Engine>) {
    let _ = ENGINE.set(engine);
    std::thread::Builder::new()
        .name("gitsync-session".into())
        .spawn(|| unsafe { message_loop() })
        .expect("spawn session hook");
}

unsafe fn message_loop() {
    unsafe {
        let class_name = wide("GitSyncSessionWnd");
        let module = GetModuleHandleW(std::ptr::null());
        let cls = WndClassW {
            style: 0,
            lpfn_wnd_proc: wnd_proc,
            cb_cls_extra: 0,
            cb_wnd_extra: 0,
            h_instance: module,
            h_icon: 0,
            h_cursor: 0,
            h_br_background: 0,
            lpsz_menu_name: std::ptr::null(),
            lpsz_class_name: class_name.as_ptr(),
        };
        if RegisterClassW(&cls) == 0 {
            crate::log_warn!("RegisterClassW 失败，关机钩子不可用");
            return;
        }
        // HWND_MESSAGE = -3：message-only 窗口，不显示、不进任务栏。
        let hwnd_message = -3isize;
        let hwnd = CreateWindowExW(
            0,
            class_name.as_ptr(),
            class_name.as_ptr(),
            0,
            0,
            0,
            0,
            0,
            hwnd_message,
            0,
            module,
            std::ptr::null_mut(),
        );
        if hwnd == 0 {
            crate::log_warn!("CreateWindowExW 失败，关机钩子不可用");
            return;
        }
        let mut msg = std::mem::zeroed::<Msg>();
        while GetMessageW(&mut msg, hwnd, 0, 0) > 0 {
            let _ = TranslateMessage(&msg);
            let _ = DispatchMessageW(&msg);
        }
    }
}
