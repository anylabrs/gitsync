//! GitSync 应用：托盘常驻 + 面板窗口。
//!
//! 立即模式下 `ui` 只读状态渲染，所有操作都发给引擎，结果经事件通道回到 `update`。
//! 配置的改动一律走 `Engine::update_config`（改内存、落盘、通知），界面从不自己改配置。

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use cpui::{
    AppControl, Bitmap, Color, CursorIcon, IconName, Locale, Options, Style, Theme, Tone, Ui,
    Window,
};
use cpui_desktop::{SingleInstance, Tray, TrayEvent, TrayItem, TrayMenu};

use crate::config::{self, Config, RepoConfig, SyncMode};
use crate::editors::{self, EditorBin};
use crate::engine::{self, Engine, ProbeInfo};
use crate::gitio;
use crate::scheduler;
use crate::state::{self, Attention, Ledger, RepoState, Status};

pub const APP_ID: &str = "io.gitsync.app";

/// 程序的身份标识（单实例、托盘都用它）。
///
/// 用 `GITSYNC_HOME` 另起一套配置时，标识带上那套目录的哈希，
/// 于是验证用的实例和日常用的实例可以同时运行、互不抢位。
pub fn app_id() -> String {
    if !config::custom_home() {
        return APP_ID.to_string();
    }
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    config::config_dir().hash(&mut hasher);
    format!("{APP_ID}.{:x}", hasher.finish())
}

const DIALOG_ADD: &str = "add";
const DIALOG_SETTINGS: &str = "settings";
const DIALOG_REMOVE: &str = "remove";
const FD_ADD_FOLDER: &str = "add-folder";

fn exit_window() -> Window {
    Window::named("exit")
}

fn absolute(path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(path)
    }
}

fn on_off(on: bool) -> &'static str {
    if on { "开" } else { "关" }
}

// ---------------------------------------------------------------------------
// 类型
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct AddDraft {
    path: String,
    mode: SyncMode,
    auto_sync: bool,
    sync_on_login: bool,
    push_on_exit: bool,
    error: Option<String>,
}

impl AddDraft {
    fn new(mode: SyncMode) -> Self {
        Self {
            path: String::new(),
            mode,
            auto_sync: true,
            sync_on_login: true,
            push_on_exit: true,
            error: None,
        }
    }
}

#[derive(Clone)]
struct SettingsDraft {
    auto_sync: bool,
    interval: u64,
    sync_on_login: bool,
    push_on_exit: bool,
    autostart: bool,
    editor: Option<String>,
}

impl SettingsDraft {
    fn from(cfg: &Config) -> Self {
        Self {
            auto_sync: cfg.settings.auto_sync,
            interval: cfg.settings.interval_minutes,
            sync_on_login: cfg.settings.sync_on_login,
            push_on_exit: cfg.settings.push_on_exit,
            autostart: cfg.settings.autostart,
            editor: cfg.settings.editor.clone(),
        }
    }
}

enum QuitPhase {
    None,
    Working,
}

/// 状态在界面上的观感。
#[derive(Clone, Copy, PartialEq, Eq)]
enum Look {
    Ok,
    Busy,
    Info,
    Warn,
    Bad,
}

impl Look {
    fn color(self, t: &Theme) -> Color {
        match self {
            Look::Ok => t.success,
            Look::Busy | Look::Info => t.accent,
            Look::Warn => t.warning,
            Look::Bad => t.danger,
        }
    }

    fn tone(self) -> Tone {
        match self {
            Look::Ok => Tone::Neutral,
            Look::Busy | Look::Info => Tone::Accent,
            Look::Warn => Tone::Warning,
            Look::Bad => Tone::Danger,
        }
    }
}

fn attention_look(a: &Attention) -> Look {
    match a {
        Attention::Locked
        | Attention::NoUpstream
        | Attention::Auth
        | Attention::Offline
        | Attention::Timeout
        | Attention::HeldDirty => Look::Warn,
        _ => Look::Bad,
    }
}

fn look_of(status: &Status) -> Look {
    match status {
        Status::Synced => Look::Ok,
        Status::Checking | Status::Syncing { .. } => Look::Busy,
        Status::Behind { .. } => Look::Info,
        Status::Dirty | Status::Ahead { .. } | Status::Diverged { .. } => Look::Warn,
        Status::Conflict { .. } => Look::Bad,
        Status::Attention(a) => attention_look(a),
    }
}

fn badge_icon(status: &Status) -> IconName {
    match status {
        Status::Synced => IconName::Check,
        Status::Checking | Status::Syncing { .. } => IconName::Refresh,
        Status::Ahead { .. } => IconName::Upload,
        Status::Behind { .. } => IconName::Download,
        Status::Diverged { .. } => IconName::ArrowLeftRight,
        Status::Dirty => IconName::Edit,
        Status::Conflict { .. } => IconName::GitMerge,
        Status::Attention(_) => IconName::Alert,
    }
}

/// 按配置里的仓库统计：(已同步, 需要处理, 总数)。只认配置里的仓库，台账里的残留不计。
fn summarize(cfg: &Config, ledger: &Ledger) -> (usize, usize, usize) {
    let mut ok = 0;
    let mut bad = 0;
    for repo in &cfg.repos {
        match ledger.get(&repo.id()).map(|s| look_of(&s.status)) {
            Some(Look::Ok) => ok += 1,
            Some(Look::Bad) => bad += 1,
            _ => {}
        }
    }
    (ok, bad, cfg.repos.len())
}

// ---------------------------------------------------------------------------
// 应用图标
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum IconState {
    Normal,
    Busy,
    Attention,
}

/// 应用图标的原始像素（RGBA，自上而下）：圆角方块加一个白色的断环（同步符号），4×4 超采样抗锯齿。
/// exe 文件里的图标也是用它画的，所以各处看到的是同一个图标。
pub fn app_icon_rgba(state: IconState, size: u32) -> Vec<u8> {
    let bg = match state {
        IconState::Normal => [37.0, 99.0, 235.0],
        IconState::Busy => [59.0, 130.0, 246.0],
        IconState::Attention => [220.0, 38.0, 38.0],
    };
    let s = size as f32;
    let radius = s * 0.25;
    let c = s / 2.0 - 0.5;
    let ring_r = s * 0.28;
    let ring_w = s * 0.07;
    let mut rgba = Vec::with_capacity((size * size * 4) as usize);
    for y in 0..size {
        for x in 0..size {
            let (mut cover, mut glyph) = (0.0f32, 0.0f32);
            for sy in 0..4 {
                for sx in 0..4 {
                    let px = x as f32 + (sx as f32 + 0.5) / 4.0;
                    let py = y as f32 + (sy as f32 + 0.5) / 4.0;
                    let dx = (px - c).abs() - (s / 2.0 - radius);
                    let dy = (py - c).abs() - (s / 2.0 - radius);
                    let d = (dx.max(0.0).powi(2) + dy.max(0.0).powi(2)).sqrt() + dx.max(dy).min(0.0)
                        - radius;
                    if d > 0.0 {
                        continue;
                    }
                    cover += 1.0 / 16.0;
                    // 断环：右上和左下各留一个缺口。
                    let (ox, oy) = (px - c, py - c);
                    if ((ox * ox + oy * oy).sqrt() - ring_r).abs() <= ring_w {
                        let deg = oy.atan2(ox).to_degrees();
                        let gap = (-72.0..=-28.0).contains(&deg) || (108.0..=152.0).contains(&deg);
                        if !gap {
                            glyph += 1.0 / 16.0;
                        }
                    }
                }
            }
            let g = glyph / cover.max(1e-6);
            let mix = |base: f32| (base + (255.0 - base) * g) as u8;
            rgba.extend([
                mix(bg[0]),
                mix(bg[1]),
                mix(bg[2]),
                (cover * 255.0).round() as u8,
            ]);
        }
    }
    rgba
}

/// 应用图标：圆角方块加一个白色的断环（同步符号）。
pub fn app_icon(state: IconState, size: u32) -> Bitmap {
    Bitmap::from_rgba(size, size, app_icon_rgba(state, size)).expect("icon")
}

/// 某个仓库的分支列表最近一次读取的情况。
#[derive(Default)]
struct BranchList {
    /// 最近一次请求的编号：晚到的旧结果不采纳。
    generation: u64,
    /// 最近一次请求的结果还没回来。
    pending: bool,
    /// 读到过的最近一次结果；从没读到过时为 None。
    result: Option<Result<engine::BranchMenu, Attention>>,
}

/// 在分支菜单里选中的动作。
enum BranchPick {
    Switch(String),
    Stash,
}

/// 现在能不能切换分支：同步、检查、拉取冲突、未完成的变基期间都不行。
fn branch_switchable(status: &Status) -> bool {
    !status.in_progress()
        && !status.is_conflict()
        && !matches!(status, Status::Attention(Attention::Rebase))
}

/// 不能切换时，分支名上悬停给出原因。
fn branch_locked_hint(status: &Status) -> &'static str {
    match status {
        s if s.is_conflict() => "先解决冲突才能切换分支",
        Status::Attention(Attention::Rebase) => "先完成变基才能切换分支",
        Status::Checking => "正在检查本地状态，稍等一下",
        _ => "同步完成后才能切换分支",
    }
}

// ---------------------------------------------------------------------------
// 应用
// ---------------------------------------------------------------------------

pub struct GitSyncApp {
    app_id: String,
    instance: Option<SingleInstance>,
    engine: Arc<Engine>,
    editors: Vec<EditorBin>,

    tray: Option<Tray>,
    tray_tried: bool,
    tray_icon_state: Option<IconState>,
    tray_menu_key: String,
    tray_tooltip: String,

    open_panel: bool,
    select_after_open: Option<String>,
    open_settings_after: bool,
    opened_exit_window: bool,

    selected: Option<String>,
    pending_remove: Option<String>,
    /// 各仓库的分支列表（给切换分支的菜单用），按仓库 id。
    branch_lists: std::collections::HashMap<String, BranchList>,
    branch_list_generation: u64,

    add: AddDraft,
    add_show: bool,
    add_close: bool,
    /// 当前输入路径的探测结果。
    add_probe: Option<(PathBuf, Result<ProbeInfo, Attention>)>,
    probe_generation: u64,
    /// 拖进窗口、正在探测的路径。
    drop_pending: Vec<(PathBuf, u64)>,
    last_add_mode: SyncMode,

    set: SettingsDraft,
    settings_open: bool,

    toasts: Vec<(String, bool)>,
    notifications: Option<Result<cpui_notify::Notifications, cpui_notify::Error>>,
    last_conflict: Option<String>,
    quit: QuitPhase,
    /// 界面起来的时刻（和调度器几乎同时）：用来算启动后那 20 秒的等待还剩多久。
    started: Instant,

    #[cfg(test)]
    test_exit_view: bool,
}

impl GitSyncApp {
    pub fn new(
        instance: Option<SingleInstance>,
        engine: Arc<Engine>,
        editors: Vec<EditorBin>,
        autostart_launch: bool,
    ) -> Self {
        let cfg = engine.cfg.lock().unwrap().clone();
        Self {
            app_id: app_id(),
            instance,
            engine,
            editors,
            tray: None,
            tray_tried: false,
            tray_icon_state: None,
            tray_menu_key: String::new(),
            tray_tooltip: String::new(),
            open_panel: !autostart_launch,
            select_after_open: None,
            open_settings_after: false,
            opened_exit_window: false,
            selected: None,
            pending_remove: None,
            branch_lists: std::collections::HashMap::new(),
            branch_list_generation: 0,
            add: AddDraft::new(SyncMode::Commit),
            add_show: false,
            add_close: false,
            add_probe: None,
            probe_generation: 0,
            drop_pending: Vec::new(),
            last_add_mode: SyncMode::Commit,
            set: SettingsDraft::from(&cfg),
            settings_open: false,
            toasts: Vec::new(),
            notifications: None,
            last_conflict: None,
            quit: QuitPhase::None,
            started: Instant::now(),
            #[cfg(test)]
            test_exit_view: false,
        }
    }

    /// 启动后的 20 秒内调度器不做任何自动同步（等网络就绪），界面显示的「下次」不能比它更早。
    fn boot_wait(&self, cfg: &Config) -> u64 {
        if !cfg.settings.sync_on_login || !cfg.repos.iter().any(|r| r.sync_on_login) {
            return 0;
        }
        scheduler::BOOT_DELAY.saturating_sub(self.started.elapsed().as_secs())
    }

    fn repo_name(&self, id: &str) -> String {
        self.engine
            .cfg
            .lock()
            .unwrap()
            .repo(id)
            .map(|r| r.display_name())
            .unwrap_or_else(|| id.to_string())
    }

    fn default_editor(&self) -> Option<EditorBin> {
        let cfg = self.engine.cfg.lock().unwrap();
        if let Some(id) = cfg.settings.editor.as_deref() {
            if let Some(b) = self.editors.iter().find(|b| b.id == id) {
                return Some(b.clone());
            }
        }
        self.editors.first().cloned()
    }

    /// 「在 X 中打开」的 X；没有编辑器时为 None。
    fn editor_name(&self) -> Option<&'static str> {
        self.default_editor().map(|b| b.name)
    }

    /// 用默认编辑器打开（没有编辑器就打开资源管理器）。
    fn open_in_editor(&mut self, path: PathBuf) {
        let bin = self.default_editor();
        if let Err(e) = editors::open_folder(bin.as_ref(), &path) {
            self.toasts.push((e, true));
        }
    }

    // ------------------------------------------------------------------
    // 托盘
    // ------------------------------------------------------------------

    fn tray_menu(&self) -> (TrayMenu, String) {
        let cfg = self.engine.cfg.lock().unwrap().clone();
        let ledger = self.engine.ledger.lock().unwrap();
        let (ok, _bad, total) = summarize(&cfg, &ledger);
        let busy = self.engine.is_busy();
        let mut menu = TrayMenu::new().item(
            TrayItem::new("hdr", format!("GitSync · {ok}/{total} 已同步")).disabled(true),
        );
        menu = menu.separator();
        menu = menu.item(TrayItem::new("open", "打开面板"));
        menu = menu.item(TrayItem::new("sync", "立即同步全部").disabled(busy));
        menu = menu.item(TrayItem::new("auto", "自动同步").checked(cfg.settings.auto_sync));
        menu = menu.item(TrayItem::new("autostart", "开机启动").checked(cfg.settings.autostart));
        menu = menu.item(TrayItem::new("settings", "设置…"));
        let mut key = format!(
            "{ok}/{total}/{busy}/{}/{}/",
            cfg.settings.auto_sync, cfg.settings.autostart
        );
        let conflicts: Vec<(String, usize)> = ledger
            .repos
            .iter()
            .filter_map(|(id, st)| match &st.status {
                Status::Conflict { files } => Some((id.clone(), files.len())),
                _ => None,
            })
            .collect();
        drop(ledger);
        if !conflicts.is_empty() {
            menu = menu.separator();
            for (id, n) in conflicts {
                key.push_str(&format!("c{id}{n};"));
                let name = cfg
                    .repo(&id)
                    .map(|r| r.display_name())
                    .unwrap_or_else(|| id.clone());
                menu = menu.item(TrayItem::new(
                    format!("c:{id}"),
                    format!("{name} · 冲突 {n} 个文件"),
                ));
            }
        }
        let quit_label = if self.engine.is_exiting() {
            "退出中…"
        } else {
            "退出（先推送）"
        };
        menu = menu.separator().item(TrayItem::new("quit", quit_label));
        (menu, key)
    }

    fn tray_state(&self) -> IconState {
        let needs_attention = {
            let ledger = self.engine.ledger.lock().unwrap();
            ledger
                .repos
                .values()
                .any(|st| look_of(&st.status) == Look::Bad)
        };
        if needs_attention {
            IconState::Attention
        } else if self.engine.is_busy() {
            IconState::Busy
        } else {
            IconState::Normal
        }
    }

    fn refresh_tray(&mut self) {
        let Some(tray) = &self.tray else { return };
        let state = self.tray_state();
        if Some(state) != self.tray_icon_state {
            tray.set_icon(&app_icon(state, 32));
            self.tray_icon_state = Some(state);
        }
        let tooltip = {
            let cfg = self.engine.cfg.lock().unwrap();
            if cfg.settings.auto_sync {
                format!("GitSync · 每 {} 分钟自动同步", cfg.settings.interval_minutes)
            } else {
                "GitSync · 自动同步已关闭".to_string()
            }
        };
        if tooltip != self.tray_tooltip {
            tray.set_tooltip(&tooltip);
            self.tray_tooltip = tooltip;
        }
        let (menu, key) = self.tray_menu();
        if key != self.tray_menu_key {
            tray.set_menu(&menu);
            self.tray_menu_key = key;
        }
    }

    fn handle_tray(&mut self, app: &mut AppControl<'_>) {
        let Some(tray) = &self.tray else { return };
        let events: Vec<TrayEvent> = tray.events().collect();
        for ev in events {
            match ev {
                TrayEvent::Clicked => self.open_panel = true,
                TrayEvent::Menu(id) => match id.as_str() {
                    "open" => self.open_panel = true,
                    "sync" => {
                        let _ = self.engine.sync_all_manual();
                    }
                    "auto" => {
                        let on = !self.engine.cfg.lock().unwrap().settings.auto_sync;
                        self.engine
                            .update_config(|cfg| cfg.settings.auto_sync = on);
                    }
                    "autostart" => {
                        let on = !self.engine.cfg.lock().unwrap().settings.autostart;
                        self.engine
                            .update_config(|cfg| cfg.settings.autostart = on);
                        let _ = crate::autostart::set(on);
                    }
                    "settings" => {
                        self.open_panel = true;
                        self.open_settings_after = true;
                    }
                    "quit" => self.begin_exit(app),
                    other => {
                        if let Some(repo_id) = other.strip_prefix("c:") {
                            self.open_panel = true;
                            self.select_after_open = Some(repo_id.to_string());
                        }
                    }
                },
                _ => {}
            }
        }
    }

    fn begin_exit(&mut self, app: &mut AppControl<'_>) {
        if matches!(self.quit, QuitPhase::Working) {
            return;
        }
        self.engine.begin_exit();
        self.quit = QuitPhase::Working;
        if !self.opened_exit_window {
            self.opened_exit_window = true;
            app.open_window(
                exit_window(),
                Options::new("退出 GitSync")
                    .size(380, 190)
                    .min_size(320, 160)
                    .resizable(false)
                    .icon(app_icon(IconState::Normal, 32))
                    .locale(Locale::zh_cn()),
            );
        }
        self.refresh_tray();
    }

    // ------------------------------------------------------------------
    // 引擎事件
    // ------------------------------------------------------------------

    /// 返回 true 表示已经请求退出。
    fn pump_events(&mut self, app: &mut AppControl<'_>) -> bool {
        let events: Vec<engine::Event> = {
            let Ok(rx) = self.engine.events.lock() else {
                return false;
            };
            rx.try_iter().collect()
        };
        for ev in events {
            match ev {
                engine::Event::RepoUpdated | engine::Event::ConfigChanged => {}
                engine::Event::Conflict { id } => {
                    self.last_conflict = Some(id.clone());
                    let name = self.repo_name(&id);
                    if let Some(Ok(n)) = self.notifications.as_ref() {
                        let _ = n.send(
                            "conflict",
                            cpui_notify::Notification::new("GitSync · 拉取冲突")
                                .body(format!("{name} 需要解决冲突后才能继续同步")),
                        );
                    }
                }
                engine::Event::ResolveDone { id, ok } => {
                    let name = self.repo_name(&id);
                    self.toasts.push((
                        if ok {
                            format!("{name}：冲突已解决并推送")
                        } else {
                            format!("{name}：冲突还没解决完")
                        },
                        !ok,
                    ));
                }
                engine::Event::BatchDone { manual } => {
                    // 用户点的那一轮给个提示。自动同步按间隔要跑很多次，不弹提示——
                    // 面板上「下次 … 后」的倒计时和每一行的「同步于 … 前」就是它的反馈。
                    if manual && matches!(self.quit, QuitPhase::None) {
                        let cfg = self.engine.cfg.lock().unwrap().clone();
                        let ledger = self.engine.ledger.lock().unwrap();
                        let (ok, bad, total) = summarize(&cfg, &ledger);
                        drop(ledger);
                        if total > 0 {
                            self.toasts.push((
                                format!("同步完成：{ok} 个正常，{bad} 个待处理"),
                                bad > 0,
                            ));
                        }
                    }
                }
                engine::Event::QuitReady { pushed, unresolved } => {
                    crate::log_info!(
                        "退出同步完成：推送 {pushed}，未解决 {}",
                        unresolved.len()
                    );
                    app.quit();
                    return true;
                }
                engine::Event::Probed {
                    path,
                    generation,
                    result,
                } => {
                    if generation == self.probe_generation {
                        self.add_probe = Some((path.clone(), result.clone()));
                    }
                    if let Some(i) =
                        self.drop_pending.iter().position(|(_, g)| *g == generation)
                    {
                        self.drop_pending.remove(i);
                        self.add_dropped(path, result);
                    }
                }
                engine::Event::Branches {
                    id,
                    generation,
                    result,
                } => {
                    // 菜单每打开一次就请求一次；只认最近那一次的结果。
                    if let Some(list) = self.branch_lists.get_mut(&id)
                        && list.generation == generation
                    {
                        list.pending = false;
                        list.result = Some(result);
                    }
                }
                engine::Event::Switched { id, ok, message } => {
                    let name = self.repo_name(&id);
                    self.toasts.push((format!("{name}：{message}"), !ok));
                }
                engine::Event::Stashed { id, ok, message } => {
                    let name = self.repo_name(&id);
                    self.toasts.push((format!("{name}：{message}"), !ok));
                    // 工作区变了：缓存的分支列表作废，下次打开现读。
                    self.branch_lists.remove(&id);
                }
            }
        }
        // 系统通知被点击 → 打开面板并选中冲突仓库。
        if let Some(Ok(n)) = self.notifications.as_ref() {
            if !n.clicked().is_empty() {
                self.open_panel = true;
                if let Some(id) = self.last_conflict.clone() {
                    self.select_after_open = Some(id);
                }
            }
        }
        false
    }

    fn add_dropped(&mut self, path: PathBuf, result: Result<ProbeInfo, Attention>) {
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.display().to_string());
        if let Err(att) = result {
            let hint = att
                .hint()
                .map(|h| format!("（{h}）"))
                .unwrap_or_default();
            self.toasts.push((
                format!("无法添加 {name}：{}{hint}", att.text()),
                true,
            ));
            return;
        }
        let repo = RepoConfig {
            path,
            mode: self.last_add_mode,
            ..Default::default()
        };
        match self.engine.add_repo(repo) {
            Ok(id) => {
                self.engine.sync_one(&id, engine::Reason::Manual);
                self.toasts
                    .push((format!("已添加 {name}，开始首次同步"), false));
            }
            Err(e) => self.toasts.push((format!("{name}：{e}"), false)),
        }
    }

    // ------------------------------------------------------------------
    // 添加仓库
    // ------------------------------------------------------------------

    fn open_add_dialog(&mut self) {
        self.add = AddDraft::new(self.last_add_mode);
        self.add_probe = None;
        self.add_show = true;
    }

    /// 对当前输入的路径发起一次后台探测。
    fn request_probe(&mut self) {
        self.probe_generation += 1;
        self.add_probe = None;
        if self.add.path.trim().is_empty() {
            return;
        }
        let path = absolute(&gitio::clean_path_input(&self.add.path));
        self.engine.probe_path(path, self.probe_generation);
    }

    /// 「添加」：只有探测通过时才会被调用。
    fn finish_add(&mut self) {
        let Some((path, Ok(_))) = &self.add_probe else {
            return;
        };
        let repo = RepoConfig {
            path: path.clone(),
            alias: None,
            mode: self.add.mode,
            auto_sync: self.add.auto_sync,
            sync_on_login: self.add.sync_on_login,
            push_on_exit: self.add.push_on_exit,
        };
        let name = repo.display_name();
        match self.engine.add_repo(repo) {
            Ok(id) => {
                self.last_add_mode = self.add.mode;
                self.add_close = true;
                self.engine.sync_one(&id, engine::Reason::Manual);
                self.toasts
                    .push((format!("已添加 {name}，开始首次同步"), false));
            }
            Err(e) => self.add.error = Some(e.to_string()),
        }
    }

    // ------------------------------------------------------------------
    // 面板
    // ------------------------------------------------------------------

    fn panel_ui(&mut self, ui: &mut Ui<'_>) {
        let cfg: Config = self.engine.cfg.lock().unwrap().clone();
        let ledger: Ledger = self.engine.ledger.lock().unwrap().clone();
        let repos: Vec<(RepoConfig, RepoState)> = cfg
            .repos
            .iter()
            .map(|r| {
                // 还没有台账记录的仓库不能当成「已同步」，显示为检查中。
                let st = ledger.get(&r.id()).cloned().unwrap_or_else(|| RepoState {
                    status: Status::Checking,
                    ..Default::default()
                });
                (r.clone(), st)
            })
            .collect();
        let (ok, bad, total) = summarize(&cfg, &ledger);
        let busy = self.engine.is_busy();
        let t = ui.theme();
        let hovering = ui.files_hovering();

        // 标题随整体状态变化：全部同步完才说「全部已同步」；有问题时醒目；其余是「有变化」
        // （未提交的改动、没推完的提交、等网络重试）——不用人处理，但也没同步完。
        let (headline, glyph, glyph_color): (String, Option<IconName>, Color) = if total == 0 {
            ("开始使用 GitSync".into(), None, t.foreground)
        } else if busy {
            ("正在同步…".into(), Some(IconName::Refresh), t.accent)
        } else if bad > 0 {
            (
                format!("{bad} 个仓库需要处理"),
                Some(IconName::Alert),
                t.danger,
            )
        } else if ok == total {
            ("全部已同步".into(), Some(IconName::Success), t.success)
        } else {
            (
                format!("{} 个仓库有变化", total - ok),
                Some(IconName::Edit),
                t.warning,
            )
        };
        // 下一次自动同步：参与自动同步的仓库里最早到期的那个（不会早于登录后的首次同步）。
        let now = state::now();
        let interval = cfg.settings.interval_secs();
        let not_before = now + self.boot_wait(&cfg);
        let next_auto: Option<u64> = if cfg.settings.auto_sync {
            repos
                .iter()
                .filter(|(r, s)| scheduler::eligible(r, s))
                .map(|(_, s)| scheduler::next_auto_at(s, now, interval).max(not_before))
                .min()
        } else {
            None
        };
        let mut sub = format!("{ok}/{total} 已同步");
        if cfg.settings.auto_sync {
            sub.push_str(&format!(
                " · 每 {} 分钟自动同步",
                cfg.settings.interval_minutes
            ));
            match next_auto {
                Some(t) if t <= now => sub.push_str(" · 即将同步"),
                Some(t) => sub.push_str(&format!(" · 下次 {}", scheduler::countdown(t - now))),
                None => sub.push_str(" · 没有可自动同步的仓库"),
            }
        } else {
            sub.push_str(" · 自动同步已关闭");
        }
        // 有倒计时时每秒重绘一次，让「下次 … 后」走起来。
        ui.request_repaint_after(std::time::Duration::from_secs(if next_auto.is_some() {
            1
        } else {
            30
        }));

        if std::mem::take(&mut self.settings_open) {
            ui.open_dialog(DIALOG_SETTINGS);
        }

        ui.column().w_fill().h_fill().children(|ui| {
            // 头部
            ui.column().w_fill().gap(8).p(16).children(|ui| {
                ui.row().w_fill().items_center().gap(8).children(|ui| {
                    if let Some(g) = glyph {
                        ui.icon(g).size(18.0).text_color(glyph_color);
                    }
                    ui.text(headline).font_medium().text_size(t.font_size_heading);
                    ui.spacer();
                    let settings = ui.button("").icon(IconName::Settings).ghost().icon_only();
                    if settings.tooltip("设置").clicked() {
                        self.set = SettingsDraft::from(&cfg);
                        ui.open_dialog(DIALOG_SETTINGS);
                    }
                });
                ui.text(sub).text_sm().muted();
                ui.row().w_fill().gap(8).children(|ui| {
                    let empty = repos.is_empty();
                    let sync = ui.button("立即同步").icon(IconName::Sync).primary().w_fill();
                    if sync.loading(busy).disabled(empty).clicked() {
                        let n = self.engine.sync_all_manual();
                        if n == 0 {
                            self.toasts.push(("没有需要同步的仓库".into(), false));
                        }
                    }
                    if ui
                        .button("添加仓库")
                        .icon(IconName::Plus)
                        .outline()
                        .w_fill()
                        .clicked()
                    {
                        self.open_add_dialog();
                    }
                });
            });

            // 列表 / 空状态 / 拖放提示
            if hovering {
                ui.container(Style::column().w_fill().h_fill().p(12)).children(|ui| {
                    ui.container(
                        Style::column()
                            .w_fill()
                            .h_fill()
                            .center()
                            .gap(10)
                            .border(1.0, t.accent)
                            .border_dashed()
                            .rounded(t.radius_lg),
                    )
                    .children(|ui| {
                        ui.icon(IconName::FolderPlus).size(28.0).text_color(t.accent);
                        ui.text("松开即可添加仓库").font_medium();
                    });
                });
            } else if repos.is_empty() {
                ui.empty("还没有仓库")
                    .icon(IconName::FolderPlus)
                    .description("把仓库文件夹拖到这里，或点击「添加仓库」")
                    .children(|ui| {
                        if ui
                            .button("添加仓库")
                            .primary()
                            .icon(IconName::Plus)
                            .clicked()
                        {
                            self.open_add_dialog();
                        }
                    });
            } else {
                ui.scroll().w_fill().h_fill().px(12).children(|ui| {
                    ui.column().w_fill().gap(4).pb(12).children(|ui| {
                        for (repo, st) in &repos {
                            let id = repo.id();
                            ui.key(id, |ui| self.repo_row(ui, repo, st));
                        }
                    });
                });
            }

            // 底部提示
            ui.row().w_fill().px(16).py(10).children(|ui| {
                ui.text("关闭窗口后仍在托盘运行，右键托盘图标可快速操作")
                    .text_sm()
                    .muted();
            });
        });

        // 拖放添加。
        let dropped: Vec<PathBuf> = ui.dropped_files().to_vec();
        if !dropped.is_empty() {
            for p in dropped {
                let p = absolute(&p);
                self.probe_generation += 1;
                let generation = self.probe_generation;
                self.engine.probe_path(p.clone(), generation);
                self.drop_pending.push((p, generation));
            }
        }

        // 文件夹选择结果。
        let picked = ui
            .file_dialog_result(FD_ADD_FOLDER)
            .and_then(|paths| paths.first().map(|p| p.to_path_buf()));
        if let Some(p) = picked {
            self.add.path = p.to_string_lossy().into_owned();
            self.add.error = None;
            self.request_probe();
        }

        if std::mem::take(&mut self.add_close) {
            ui.close_dialog(DIALOG_ADD);
        }
        if std::mem::take(&mut self.add_show) {
            ui.open_dialog(DIALOG_ADD);
        }

        self.toasts_ui(ui);
        self.add_dialog(ui);
        self.settings_dialog(ui);
        self.remove_dialog(ui);
    }

    fn repo_row(&mut self, ui: &mut Ui<'_>, repo: &RepoConfig, st: &RepoState) {
        let id = repo.id();
        let expanded = self.selected.as_deref() == Some(id.as_str());
        let look = look_of(&st.status);
        let t = ui.theme();
        let tile_bg = t.background.mix(look.color(&t), 0.14);
        let tile_fg = look.color(&t);
        let name = repo.display_name();
        let path = repo.path.display().to_string();
        let branch = st.branch.clone();
        let snapshot = repo.mode == SyncMode::Snapshot;
        let paused = st.paused_by_user;
        let status = st.status.clone();
        let synced = st.last_sync.map(|ts| {
            format!(
                "同步于 {}",
                state::relative_time(state::now().saturating_sub(ts))
            )
        });
        // 分支名是可以点开的分支菜单；不能切换时和原来一样只是一段文字。
        let switchable = branch_switchable(&status);
        let branch_label = branch.clone().unwrap_or_else(|| "HEAD".to_string());
        // 分支菜单一打开就要现读分支列表；这个标记把「按下」从渲染闭包里带出来。
        let mut want_branches = false;

        ui.column()
            .w_fill()
            .rounded(t.radius)
            .when(expanded, |s| s.bg(t.muted))
            .hover(|s| s.bg(t.muted))
            .children(|ui| {
                let (_, row) = ui
                    .row()
                    .w_fill()
                    .items_center()
                    .gap(10)
                    .px(10)
                    .py(8)
                    .children_with_response(|ui| {
                        // 图标块：颜色就是状态。
                        ui.row()
                            .w(34)
                            .h(34)
                            .center()
                            .rounded(t.radius)
                            .bg(tile_bg)
                            .children(|ui| {
                                ui.icon(IconName::GitBranch)
                                    .size(16.0)
                                    .text_color(tile_fg);
                            });
                        ui.column().w_fill().gap(2).children(|ui| {
                            ui.row().w_fill().items_center().gap(6).children(|ui| {
                                // 名字过长时截断，否则占自然宽度，让分支名紧跟其后。
                                ui.container(Style::default().max_w(220.0).min_w(0.0))
                                    .children(|ui| {
                                        ui.text(name).font_medium().truncate();
                                    });
                                if switchable {
                                    let (_, trigger) = ui
                                        .row()
                                        .items_center()
                                        .gap(3)
                                        .px(5)
                                        .py(1)
                                        .rounded(t.radius)
                                        .mono()
                                        .text_sm()
                                        .muted()
                                        .hover(|s| s.bg(t.foreground.alpha(0.08)))
                                        .children_with_response(|ui| {
                                            // 分支名过长时截断，别把后面的徽章挤出窗口。
                                            ui.container(Style::default().max_w(160.0).min_w(0.0))
                                                .children(|ui| {
                                                    ui.text(&branch_label).truncate();
                                                });
                                            ui.icon(IconName::ChevronDown).size(12.0);
                                        });
                                    // 菜单在按下的那一刻就开了；松开时再读分支列表，按住不放也只请求一次。
                                    want_branches |= trigger.clicked();
                                    ui.tooltip(&trigger, "切换分支");
                                    let list = self
                                        .branch_lists
                                        .get(&id)
                                        .and_then(|l| l.result.as_ref());
                                    if let Some(pick) = ui
                                        .dropdown_menu(&trigger)
                                        .children(|ui| self.branch_menu(ui, list))
                                        .flatten()
                                    {
                                        match pick {
                                            BranchPick::Switch(target) => {
                                                self.engine.switch_branch(&id, &target)
                                            }
                                            BranchPick::Stash => self.engine.stash_changes(&id),
                                        }
                                    }
                                } else if let Some(b) = &branch {
                                    // 悬停说明为什么现在不能切换。
                                    let label = ui.text(b).mono().text_sm().muted().response();
                                    ui.tooltip(&label, branch_locked_hint(&status));
                                }
                                if snapshot {
                                    ui.badge("快照");
                                }
                                if paused {
                                    ui.badge("已暂停");
                                }
                                ui.spacer();
                            });
                            ui.row().w_fill().items_center().gap(8).children(|ui| {
                                ui.text(path).text_sm().muted().w_fill().truncate();
                                match synced {
                                    Some(s) => {
                                        ui.text(s).text_sm().muted();
                                    }
                                    None => {
                                        ui.text("尚未同步").text_sm().muted();
                                    }
                                }
                            });
                        });
                        self.status_badge(ui, &status);
                    });
                if row.hovered() {
                    ui.set_cursor(CursorIcon::Pointer);
                }
                if want_branches {
                    self.load_branches(&id);
                }
                if row.clicked() {
                    self.selected = if expanded {
                        None
                    } else {
                        Some(id.clone())
                    };
                }
                ui.context_menu(&row)
                    .children(|ui| self.row_menu(ui, repo, st));
                if expanded {
                    ui.container(
                        Style::column()
                            .w_fill()
                            .items_start()
                            .pl(54)
                            .pr(10)
                            .pb(10)
                            .gap(8),
                    )
                    .children(|ui| self.repo_detail(ui, repo, st));
                }
            });
    }

    fn status_badge(&self, ui: &mut Ui<'_>, status: &Status) {
        if status.in_progress() {
            let color = look_of(status).color(&ui.theme());
            ui.row().items_center().gap(6).children(|ui| {
                ui.spinner();
                ui.text(status.label()).text_sm().text_color(color);
            });
        } else {
            ui.badge(status.label())
                .tone(look_of(status).tone())
                .icon(badge_icon(status));
        }
    }

    fn repo_detail(&mut self, ui: &mut Ui<'_>, repo: &RepoConfig, st: &RepoState) {
        let id = repo.id();
        let status = st.status.clone();
        let t = ui.theme();
        let busy = status.in_progress();
        let conflict = status.is_conflict();
        let editor = self.editor_name();
        let paused = st.paused_by_user;
        // 这个仓库参与自动同步时，它下一次到期在什么时候（不会早于登录后的首次同步）。
        let next_auto_text = scheduler::eligible(repo, st).then(|| {
            let cfg = self.engine.cfg.lock().unwrap();
            let interval = cfg.settings.interval_secs();
            let boot_wait = self.boot_wait(&cfg);
            drop(cfg);
            let now = state::now();
            let at = scheduler::next_auto_at(st, now, interval).max(now + boot_wait);
            scheduler::countdown(at.saturating_sub(now))
        });
        // 说明
        match &status {
            Status::Conflict { files } => {
                let n = files.len();
                ui.alert(format!("{n} 个文件要手动合并，处理完会自动继续同步"))
                    .title("拉取时产生冲突")
                    .tone(Tone::Danger);
                ui.column().gap(3).children(|ui| {
                    for f in files.iter().take(6) {
                        ui.row().gap(6).items_center().children(|ui| {
                            ui.icon(IconName::FileDiff)
                                .size(14.0)
                                .text_color(t.muted_foreground);
                            ui.text(f).mono().text_sm().truncate();
                        });
                    }
                    if n > 6 {
                        ui.text(format!("… 还有 {} 个", n - 6)).text_sm().muted();
                    }
                });
            }
            Status::Attention(a) => {
                // 优先给可操作的建议，没有建议时说明原因。
                let text = a
                    .hint()
                    .map(str::to_string)
                    .or_else(|| st.last_message.clone());
                if let Some(text) = text {
                    ui.alert(text).title(a.text()).tone(attention_look(a).tone());
                }
            }
            _ => {
                if let Some(m) = &st.last_message {
                    ui.text(m).text_sm().muted();
                }
            }
        }

        if let Some(text) = next_auto_text {
            ui.text(format!("下次自动同步 {text}")).text_sm().muted();
        }

        ui.row().gap(6).flex_wrap().children(|ui| {
            if conflict {                let label = match editor {
                    Some(e) => format!("在 {e} 中解决"),
                    None => "在编辑器中解决".to_string(),
                };
                if ui.button(label).icon(IconName::GitMerge).primary().small().clicked() {
                    self.engine.resolve_with_editor(&id);
                }
                if ui.button("打开仓库").outline().small().clicked() {
                    self.open_in_editor(repo.path.clone());
                }
                if ui.button("放弃本次拉取").ghost().small().clicked() {
                    self.engine.abort_pull(&id);
                }
            } else {
                let sync = ui.button("立即同步").icon(IconName::Sync).outline().small();
                if sync.disabled(busy).clicked() {
                    self.engine.sync_one(&id, engine::Reason::Manual);
                }
                let open_label = match editor {
                    Some(e) => format!("在 {e} 中打开"),
                    None => "打开文件夹".to_string(),
                };
                if ui.button(open_label).outline().small().clicked() {
                    self.open_in_editor(repo.path.clone());
                }
                if editor.is_some()
                    && ui
                        .button("文件夹")
                        .icon(IconName::FolderOpen)
                        .ghost()
                        .small()
                        .clicked()
                {
                    let _ = editors::open_in_explorer(&repo.path);
                }
                let pause = if paused {
                    "恢复自动同步"
                } else {
                    "暂停自动同步"
                };
                if ui.button(pause).ghost().small().clicked() {
                    self.engine
                        .update_repo(&id, |s| s.paused_by_user = !s.paused_by_user);
                }
                if ui
                    .button("移除")
                    .icon(IconName::Trash)
                    .ghost()
                    .small()
                    .clicked()
                {
                    self.pending_remove = Some(id.clone());
                    ui.open_dialog(DIALOG_REMOVE);
                }
            }
        });
    }

    /// 请引擎读一遍某仓库的分支列表；上一次的结果还没回来时不重复请求。
    fn load_branches(&mut self, id: &str) {
        if self.branch_lists.get(id).is_some_and(|l| l.pending) {
            return;
        }
        self.branch_list_generation += 1;
        let generation = self.branch_list_generation;
        let entry = self.branch_lists.entry(id.to_string()).or_default();
        entry.generation = generation;
        entry.pending = true;
        self.engine.load_branches(id, generation);
    }

    /// 分支菜单的内容。有未提交的改动时分支项全部禁用，只留「贮藏改动」。
    fn branch_menu(
        &self,
        ui: &mut Ui<'_>,
        list: Option<&Result<engine::BranchMenu, Attention>>,
    ) -> Option<BranchPick> {
        let menu = match list {
            None => {
                ui.menu_item("正在读取分支…").disabled(true);
                return None;
            }
            Some(Err(att)) => {
                ui.menu_item(format_args!("读取分支失败：{}", att.text()))
                    .disabled(true);
                return None;
            }
            Some(Ok(menu)) => menu,
        };
        let mut pick = None;
        if menu.blocked {
            if menu.can_stash {
                // 贮藏不碰未跟踪的新文件，所以只对已跟踪文件的改动有用。
                if ui
                    .menu_item("贮藏改动（stash）")
                    .icon(IconName::Archive)
                    .description("有未提交的改动，先贮藏或提交再切换")
                    .clicked()
                {
                    pick = Some(BranchPick::Stash);
                }
            } else {
                // 只有新文件的快照模式仓库：同步一下就提交成快照了。
                ui.menu_item("有未提交的新文件").disabled(true).description(
                    "快照模式会把它们提交成快照：先点「立即同步」，再切换分支",
                );
            }
        }
        ui.menu_label("本地分支");
        let (mut locals, mut remotes): (Vec<&gitio::Branch>, Vec<&gitio::Branch>) =
            (Vec::new(), Vec::new());
        for b in &menu.branches {
            if b.remote_only {
                remotes.push(b);
            } else {
                locals.push(b);
            }
        }
        if locals.len() <= 1 && remotes.is_empty() {
            ui.menu_item("没有其他分支").disabled(true);
        }
        for b in locals.drain(..) {
            if b.current {
                ui.menu_item(&b.name).checked(true).disabled(true);
            } else if ui
                .menu_item(&b.name)
                .disabled(menu.blocked)
                .clicked()
            {
                pick = Some(BranchPick::Switch(b.name.clone()));
            }
        }
        if !remotes.is_empty() {
            ui.menu_separator();
            ui.menu_label("远程分支 · 切换时新建本地分支");
            for b in remotes.drain(..) {
                if ui
                    .menu_item(&b.name)
                    .icon(IconName::Cloud)
                    .disabled(menu.blocked)
                    .clicked()
                {
                    pick = Some(BranchPick::Switch(b.name.clone()));
                }
            }
        }
        pick
    }

    fn row_menu(&mut self, ui: &mut Ui<'_>, repo: &RepoConfig, st: &RepoState) {
        let id = repo.id();
        let paused = st.paused_by_user;
        if ui.menu_item("立即同步").clicked() {
            self.engine.sync_one(&id, engine::Reason::Manual);
        }
        if ui.menu_item("在编辑器中打开").clicked() {
            self.open_in_editor(repo.path.clone());
        }
        if ui.menu_item("打开文件夹").clicked() {
            let _ = editors::open_in_explorer(&repo.path);
        }
        ui.menu_separator();
        let label = if paused {
            "恢复自动同步"
        } else {
            "暂停自动同步"
        };
        if ui.menu_item(label).clicked() {
            self.engine
                .update_repo(&id, |s| s.paused_by_user = !s.paused_by_user);
        }
        if ui.menu_item("移除").danger().clicked() {
            self.pending_remove = Some(id.clone());
            ui.open_dialog(DIALOG_REMOVE);
        }
    }

    fn toasts_ui(&mut self, ui: &mut Ui<'_>) {
        for (msg, danger) in self.toasts.drain(..) {
            if danger {
                ui.toast(msg).danger();
            } else {
                ui.toast(msg);
            }
        }
    }

    // ------------------------------------------------------------------
    // 对话框
    // ------------------------------------------------------------------

    fn add_dialog(&mut self, ui: &mut Ui<'_>) {
        ui.dialog(DIALOG_ADD).title("添加仓库").children(|ui| {
            ui.column().w(380).gap(12).children(|ui| {
                ui.field("仓库路径").children(|ui| {
                    ui.row()
                        .w_fill()
                        .items_center()
                        .gap(6)
                        .children(|ui| {
                            let changed = ui
                                .text_input(&mut self.add.path)
                                .placeholder(r"D:\Projects\my-repo")
                                .changed();
                            if changed {
                                self.add.error = None;
                                self.request_probe();
                            }
                            if ui.button("浏览…").outline().clicked() {
                                ui.show_file_dialog(
                                    FD_ADD_FOLDER,
                                    cpui::FileDialog::open_folder(),
                                );
                            }
                        });
                });
                self.add_probe_line(ui);

                ui.text("同步方式").text_sm().muted().font_medium();
                ui.radio(&mut self.add.mode, SyncMode::Commit, "提交模式");
                ui.container(Style::default().pl(26).pb(2)).children(|ui| {
                    ui.text("只同步你已经提交的内容，未提交的改动不碰。")
                        .text_sm()
                        .muted();
                });
                ui.radio(&mut self.add.mode, SyncMode::Snapshot, "快照模式");
                ui.container(Style::default().pl(26)).children(|ui| {
                    ui.text("自动把本地改动提交并推送，适合笔记、配置。")
                        .text_sm()
                        .muted();
                });

                ui.separator();
                ui.row().gap(16).children(|ui| {
                    ui.checkbox(&mut self.add.auto_sync, "定时自动同步");
                    ui.checkbox(&mut self.add.sync_on_login, "登录时同步");
                    ui.checkbox(&mut self.add.push_on_exit, "退出时推送");
                });

                if let Some(err) = self.add.error.clone() {
                    let color = ui.theme().danger;
                    ui.text(err).text_sm().text_color(color);
                }
                ui.row().w_fill().gap(8).children(|ui| {
                    if ui.button("取消").outline().w_fill().clicked() {
                        ui.close_dialog(DIALOG_ADD);
                    }
                    let typed = !self.add.path.trim().is_empty();
                    let ready = matches!(self.add_probe, Some((_, Ok(_))));
                    let add = ui.button("添加").primary().icon(IconName::Plus).w_fill();
                    if add.disabled(!typed || !ready).clicked() {
                        self.finish_add();
                    }
                });
            });
        });
    }

    fn add_probe_line(&self, ui: &mut Ui<'_>) {
        if self.add.path.trim().is_empty() {
            return;
        }
        let t = ui.theme();
        match &self.add_probe {
            None => {
                ui.row().gap(8).items_center().children(|ui| {
                    ui.spinner();
                    ui.text("正在检查…").text_sm().muted();
                });
            }
            Some((_, Err(att))) => {
                let text = att
                    .hint()
                    .map(|h| format!("{}。{h}", att.text()))
                    .unwrap_or_else(|| att.text());
                ui.alert(text).title("无法添加").tone(attention_look(att).tone());
            }
            Some((_, Ok(info))) => {
                ui.row().gap(8).items_center().children(|ui| {
                    ui.icon(IconName::Success).size(16.0).text_color(t.success);
                    let mut parts = Vec::new();
                    match &info.branch {
                        Some(b) => parts.push(format!("分支 {b}")),
                        None => parts.push("游离头指针".into()),
                    }
                    match &info.upstream {
                        Some(u) => parts.push(format!("跟踪 {u}")),
                        None => parts.push("还没有上游".into()),
                    }
                    parts.push(format!("{} 处改动", info.changed));
                    ui.text(parts.join(" · ")).text_sm();
                });
                match &info.remote {
                    Some(remote) => {
                        ui.text(remote).mono().text_sm().muted();
                    }
                    None => {
                        ui.text("这个仓库没有 origin 远程，需要先添加").text_sm().muted();
                    }
                }
            }
        }
    }

    fn settings_dialog(&mut self, ui: &mut Ui<'_>) {
        let auto = self.set.auto_sync;
        let current = self.set.editor.clone();
        ui.dialog(DIALOG_SETTINGS).title("设置").children(|ui| {
            ui.column().w(380).gap(10).children(|ui| {
                ui.text("同步").text_sm().muted().font_medium();
                ui.checkbox(&mut self.set.auto_sync, "定时自动同步");
                ui.field("同步间隔")
                    .description("两次自动同步之间至少间隔多久")
                    .children(|ui| {
                        ui.row().gap(8).items_center().children(|ui| {
                            ui.container(Style::default().w(150)).children(|ui| {
                                ui.number_input(
                                    &mut self.set.interval,
                                    config::MIN_INTERVAL..=config::MAX_INTERVAL,
                                )
                                .disabled(!auto);
                            });
                            ui.text("分钟").muted();
                        });
                    });
                ui.checkbox(&mut self.set.sync_on_login, "登录后自动同步一次");
                ui.checkbox(&mut self.set.push_on_exit, "退出或关机时提交并推送");

                ui.separator();
                ui.text("系统").text_sm().muted().font_medium();
                ui.checkbox(&mut self.set.autostart, "开机自启动（在托盘运行）");
                ui.field("冲突时使用的编辑器")
                    .description("用于三方合并，以及「在编辑器中打开」")
                    .children(|ui| {
                        let mut options: Vec<(Option<String>, String)> =
                            vec![(None, "自动选择".into())];
                        for b in &self.editors {
                            options.push((Some(b.id.to_string()), b.name.to_string()));
                        }
                        if current.is_some()
                            && !options.iter().any(|(v, _)| *v == current)
                        {
                            options.push((current.clone(), "（未检测到）".into()));
                        }
                        ui.select(&mut self.set.editor, &options);
                    });

                ui.row().w_fill().gap(8).pt(4).children(|ui| {
                    if ui.button("取消").outline().w_fill().clicked() {
                        ui.close_dialog(DIALOG_SETTINGS);
                    }
                    if ui.button("保存").primary().w_fill().clicked() {
                        let draft = self.set.clone();
                        self.engine.update_config(|cfg| {
                            cfg.settings.auto_sync = draft.auto_sync;
                            cfg.settings.interval_minutes =
                                draft.interval.clamp(config::MIN_INTERVAL, config::MAX_INTERVAL);
                            cfg.settings.sync_on_login = draft.sync_on_login;
                            cfg.settings.push_on_exit = draft.push_on_exit;
                            cfg.settings.autostart = draft.autostart;
                            cfg.settings.editor = draft.editor.clone();
                        });
                        crate::log_info!(
                            "设置已保存：自动同步{}，间隔 {} 分钟，登录后同步{}，退出推送{}，开机自启动{}",
                            on_off(draft.auto_sync),
                            draft.interval,
                            on_off(draft.sync_on_login),
                            on_off(draft.push_on_exit),
                            on_off(draft.autostart),
                        );
                        let _ = crate::autostart::set(draft.autostart);
                        ui.close_dialog(DIALOG_SETTINGS);
                        self.toasts.push(("设置已保存".into(), false));
                    }
                });
            });
        });
    }

    fn remove_dialog(&mut self, ui: &mut Ui<'_>) {
        let confirmed = ui
            .alert_dialog(DIALOG_REMOVE, "移除这个仓库？")
            .description("只从 GitSync 的列表里移除，不会删除任何文件。")
            .confirm("移除")
            .danger()
            .confirmed();
        if confirmed {
            if let Some(id) = self.pending_remove.take() {
                self.engine.remove_repo(&id);
                self.branch_lists.remove(&id);
                self.selected = None;
                self.toasts.push(("已移除".into(), false));
            }
        }
    }

    fn exit_ui(&mut self, ui: &mut Ui<'_>) {
        let active = self.engine.active_count();
        let unresolved = self.engine.exit_unresolved();
        ui.column().w_fill().h_fill().p(20).gap(12).children(|ui| {
            ui.row().items_center().gap(10).children(|ui| {
                ui.image(&app_icon(IconState::Normal, 32));
                ui.text("正在完成退出前的同步").font_medium();
            });
            ui.text(if active > 0 {
                format!("还有 {active} 个仓库在提交或推送…")
            } else {
                "马上就好…".to_string()
            })
            .text_sm()
            .muted();
            if !unresolved.is_empty() {
                ui.alert(format!(
                    "跳过：{}。下次启动会再尝试。",
                    unresolved.join("、")
                ))
                .tone(Tone::Warning);
            }
            ui.row().w_fill().justify_end().children(|ui| {
                if ui.button("立即退出").outline().clicked() {
                    ui.quit();
                }
            });
        });
    }
}

impl cpui::App for GitSyncApp {
    fn ui(&mut self, ui: &mut Ui<'_>) {
        let exit = ui.window() == exit_window();
        #[cfg(test)]
        let exit = exit || self.test_exit_view;
        if exit {
            self.exit_ui(ui);
        } else {
            self.panel_ui(ui);
        }
    }

    fn update(&mut self, app: &mut AppControl<'_>) {
        // 引擎发完事件要靠它唤醒界面。
        self.engine.wake_with(app.waker());

        // 托盘：建一次，常驻。
        if !self.tray_tried {
            self.tray_tried = true;
            match Tray::new(&self.app_id, &app_icon(IconState::Normal, 32)) {
                Ok(tray) => {
                    tray.wake_with(app.waker());
                    let (menu, key) = self.tray_menu();
                    tray.set_menu(&menu);
                    self.tray_menu_key = key;
                    self.tray_icon_state = Some(IconState::Normal);
                    self.tray = Some(tray);
                }
                Err(e) => {
                    crate::log_warn!("托盘不可用：{e}");
                    // 没托盘就别隐形：直接开面板。
                    self.open_panel = true;
                }
            }
        }

        // 系统通知：建一次。
        if self.notifications.is_none() {
            let waker = app.waker();
            self.notifications = Some(cpui_notify::Notifications::new("GitSync", waker));
        }

        // 单实例：后续启动 → 唤出面板。
        if let Some(instance) = &self.instance {
            instance.wake_with(app.waker());
            for act in instance.activations() {
                let autostart = act.args().iter().any(|a| a.to_string_lossy() == "--autostart");
                if !autostart {
                    self.open_panel = true;
                    app.focus_window_with_token(Window::MAIN, act.activation_token());
                }
            }
        }

        self.handle_tray(app);
        if self.pump_events(app) {
            return;
        }
        self.refresh_tray();

        if self.open_panel {
            self.open_panel = false;
            if let Some(sel) = self.select_after_open.take() {
                self.selected = Some(sel);
            }
            if self.open_settings_after {
                self.open_settings_after = false;
                let cfg = self.engine.cfg.lock().unwrap().clone();
                self.set = SettingsDraft::from(&cfg);
                self.settings_open = true;
            }
            app.open_window(
                Window::MAIN,
                Options::new("GitSync")
                    .size(460, 600)
                    .min_size(400, 440)
                    .icon(app_icon(IconState::Normal, 32))
                    .locale(Locale::zh_cn()),
            );
        }

        // 面板没开时，提示不必攒着。
        if !app.windows().iter().any(|w| *w == Window::MAIN) {
            self.toasts.clear();
        }
        // 无托盘且无窗口 → 退出，避免隐形进程。
        if self.tray.is_none() && app.windows().is_empty() {
            app.quit();
        }
    }
}

// ---------------------------------------------------------------------------
// 界面截图：把面板离屏渲染成图片，供开发时肉眼检查（cargo test -- --ignored）。
// ---------------------------------------------------------------------------

#[cfg(test)]
mod snapshot {
    use super::*;
    use cpui::{Context, Offscreen, Snapshot};
    use std::sync::Mutex;

    fn repo(path: &str, mode: SyncMode) -> RepoConfig {
        RepoConfig {
            path: PathBuf::from(path),
            mode,
            ..Default::default()
        }
    }

    fn st(status: Status, branch: &str, ago_secs: u64, message: Option<&str>) -> RepoState {
        RepoState {
            status,
            branch: Some(branch.into()),
            last_sync: Some(state::now().saturating_sub(ago_secs)),
            last_message: message.map(str::to_string),
            ..Default::default()
        }
    }

    /// 样例仓库：路径都是虚构的，只用于截图和 README。
    const NOTES: &str = r"C:\Users\me\Documents\Notes";
    const DOTFILES: &str = r"D:\Projects\dotfiles";
    const GITSYNC: &str = r"D:\Projects\gitsync";
    const BLOG: &str = r"D:\Projects\blog";
    const REPORT: &str = r"D:\Works\report";
    const TOOLS: &str = r"D:\Works\tools";

    fn sample_app(with_repos: bool) -> (GitSyncApp, Arc<Engine>, PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "gitsync-snap-{}-{with_repos}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let repos: Vec<RepoConfig> = if with_repos {
            vec![
                repo(NOTES, SyncMode::Snapshot),
                repo(DOTFILES, SyncMode::Snapshot),
                repo(GITSYNC, SyncMode::Commit),
                repo(BLOG, SyncMode::Commit),
                repo(REPORT, SyncMode::Commit),
                repo(TOOLS, SyncMode::Snapshot),
            ]
        } else {
            Vec::new()
        };
        // 一切正常的样子：全部同步完；最近的一次在 3 分钟前，最久的在 18 分钟前。
        let mut ledger = Ledger::default();
        for (path, ago_secs, message) in [
            (NOTES, 180, "已提交快照，已推送"),
            (DOTFILES, 840, "已提交快照，已推送"),
            (GITSYNC, 660, "已拉取远程，已推送"),
            (BLOG, 540, "已推送"),
            (REPORT, 360, "已拉取远程"),
            (TOOLS, 1080, "已是最新"),
        ] {
            let id = crate::config::repo_id(Path::new(path));
            *ledger.entry_or_default(&id) = st(Status::Synced, "main", ago_secs, Some(message));
        }
        let report = crate::config::repo_id(Path::new(REPORT));
        ledger.repos.get_mut(&report).unwrap().branch = Some("feature/q4".into());

        let cfg = Arc::new(Mutex::new(Config {
            settings: config::Settings {
                interval_minutes: 30,
                editor: Some("winc".into()),
                ..Default::default()
            },
            repos,
        }));
        let ledger = Arc::new(Mutex::new(ledger));
        let engine = Engine::start(dir.clone(), cfg, ledger);
        let app = GitSyncApp::new(None, engine.clone(), editors::detect_all(), false);
        (app, engine, dir)
    }

    /// 把应用图标写成多尺寸的 .ico：每个尺寸一张未压缩的 32 位位图。嵌进 exe 之后它就是
    /// 程序图标——资源管理器里的文件图标、快捷方式，以及任务栏在窗口没有大图标时的退路，
    /// 用的都是它。
    fn write_ico(path: &Path, sizes: &[u32]) {
        /// 单个尺寸的图像数据：BITMAPINFOHEADER + 像素（自下而上，BGRA）+ AND 掩码。
        fn image(size: u32) -> Vec<u8> {
            let rgba = app_icon_rgba(IconState::Normal, size);
            let mask_row = ((size as usize + 31) / 32) * 4;
            let mask_len = mask_row * size as usize;
            let mut data = Vec::with_capacity(40 + rgba.len() + mask_len);
            data.extend_from_slice(&40u32.to_le_bytes()); // biSize
            data.extend_from_slice(&(size as i32).to_le_bytes()); // biWidth
            data.extend_from_slice(&((size * 2) as i32).to_le_bytes()); // biHeight：像素和掩码加在一起
            data.extend_from_slice(&1u16.to_le_bytes()); // biPlanes
            data.extend_from_slice(&32u16.to_le_bytes()); // biBitCount
            data.extend_from_slice(&0u32.to_le_bytes()); // BI_RGB，不压缩
            data.extend_from_slice(&((rgba.len() + mask_len) as u32).to_le_bytes()); // biSizeImage
            data.extend_from_slice(&[0; 16]); // 分辨率、颜色数，都填 0
            for y in (0..size).rev() {
                for x in 0..size {
                    let i = ((y * size + x) * 4) as usize;
                    data.extend_from_slice(&[rgba[i + 2], rgba[i + 1], rgba[i], rgba[i + 3]]);
                }
            }
            // AND 掩码：32 位图标靠 alpha 透明，全 0 即可。
            data.resize(40 + rgba.len() + mask_len, 0);
            data
        }

        // 目录项在前，图像数据在后。尺寸从大到小排。
        let images: Vec<Vec<u8>> = sizes.iter().map(|&s| image(s)).collect();
        let mut file = Vec::new();
        file.extend_from_slice(&[0, 0, 1, 0]); // 保留字段，类型 1 = 图标
        file.extend_from_slice(&(sizes.len() as u16).to_le_bytes());
        let mut offset = 6 + 16 * sizes.len();
        for (size, image) in sizes.iter().zip(&images) {
            // 宽高各占一个字节，256 记作 0。
            let side = u8::from(*size != 256) * (*size as u8);
            file.extend_from_slice(&[side, side, 0, 0]);
            file.extend_from_slice(&1u16.to_le_bytes()); // 颜色平面
            file.extend_from_slice(&32u16.to_le_bytes()); // 位深
            file.extend_from_slice(&(image.len() as u32).to_le_bytes());
            file.extend_from_slice(&(offset as u32).to_le_bytes());
            offset += image.len();
        }
        for image in &images {
            file.extend_from_slice(image);
        }
        std::fs::write(path, file).unwrap();
    }

    fn write_bmp(path: &Path, snap: &Snapshot) -> std::io::Result<()> {
        let w = snap.width as usize;
        let h = snap.height as usize;
        let row = (w * 3 + 3) & !3;
        let total_len = 54 + row * h;
        let mut data = vec![0u8; total_len];
        data[..2].copy_from_slice(b"BM");
        data[2..6].copy_from_slice(&(total_len as u32).to_le_bytes());
        data[10..14].copy_from_slice(&54u32.to_le_bytes());
        data[14..18].copy_from_slice(&40u32.to_le_bytes());
        data[18..22].copy_from_slice(&(w as i32).to_le_bytes());
        data[22..26].copy_from_slice(&(h as i32).to_le_bytes());
        data[26..28].copy_from_slice(&1u16.to_le_bytes());
        data[28..30].copy_from_slice(&24u16.to_le_bytes());
        data[34..38].copy_from_slice(&((row * h) as u32).to_le_bytes());
        for y in 0..h {
            for x in 0..w {
                let p = snap.pixels[y * w + x];
                let o = 54 + (h - 1 - y) * row + x * 3;
                data[o] = (p & 0xFF) as u8;
                data[o + 1] = ((p >> 8) & 0xFF) as u8;
                data[o + 2] = ((p >> 16) & 0xFF) as u8;
            }
        }
        std::fs::write(path, data)
    }

    /// 离屏渲染到画面稳定（对话框的淡入淡出等过渡走完）为止。
    fn render(app: &mut GitSyncApp, dark: bool, w: f32, h: f32) -> Offscreen {
        render_clicking(app, dark, w, h, &[])
    }

    /// 同 [`render`]；依次在 `clicks` 的每个位置按下、松开一次，菜单这类要点开的东西靠它
    /// 出现在画面里。两次点击之间把指针挪到标题上，免得截到悬停提示。
    fn render_clicking(
        app: &mut GitSyncApp,
        dark: bool,
        w: f32,
        h: f32,
        clicks: &[(f32, f32)],
    ) -> Offscreen {
        let mut target = Offscreen::new(w, h, 2.0).expect("offscreen");
        let mut ctx = Context::new(if dark { Theme::dark() } else { Theme::light() });
        ctx.set_locale(Locale::zh_cn());
        // 逐帧推进时间，让过渡走完。
        let start = std::time::Instant::now();
        for i in 0..12 + 2 * clicks.len() {
            ctx.input.time = Some(start + std::time::Duration::from_millis(80 * i as u64));
            // 第 k 次点击：第 6 + 2k 帧按下，下一帧松开。
            let press = clicks.iter().enumerate().find_map(|(k, at)| {
                (i == 6 + 2 * k).then_some((Some(*at), true, false))
            });
            let release = clicks.iter().enumerate().find_map(|(k, at)| {
                (i == 7 + 2 * k).then_some((Some(*at), false, true))
            });
            // 没有点击的场景里指针始终不在窗口内，画面和以前一模一样。
            let idle = (!clicks.is_empty()).then_some((30.0, 30.0));
            let (pointer, pressed, released) =
                press.or(release).unwrap_or((idle, false, false));
            ctx.input.pointer = pointer;
            ctx.input.pressed = pressed;
            ctx.input.down = pressed;
            ctx.input.released = released;
            ctx.frame(&mut target, app);
        }
        target
    }

    fn shot(app: &mut GitSyncApp, out: &Path, name: &str, dark: bool, w: f32, h: f32) {
        shot_clicking(app, out, name, dark, w, h, &[]);
    }

    fn shot_clicking(
        app: &mut GitSyncApp,
        out: &Path,
        name: &str,
        dark: bool,
        w: f32,
        h: f32,
        clicks: &[(f32, f32)],
    ) {
        let target = render_clicking(app, dark, w, h, clicks);
        write_bmp(&out.join(format!("{name}.bmp")), target.snapshot()).unwrap();
    }

    /// 分支菜单的样例：两个本地分支、两个只在远程的。
    fn sample_branches() -> engine::BranchMenu {
        let branch = |name: &str, current: bool, remote_only: bool| gitio::Branch {
            name: name.into(),
            current,
            remote_only,
        };
        engine::BranchMenu {
            blocked: false,
            can_stash: false,
            branches: vec![
                branch("main", true, false),
                branch("feature/sync-log", false, false),
                branch("drafts", false, true),
                branch("release", false, true),
            ],
        }
    }

    /// 把一份现成的分支列表塞给某个仓库，并让界面以为引擎还在读：样例仓库的路径是虚构的，
    /// 真去读只会失败。
    fn seed_branches(app: &mut GitSyncApp, id: &str, menu: engine::BranchMenu) {
        app.branch_lists.insert(
            id.to_string(),
            BranchList {
                generation: 1,
                pending: true,
                result: Some(Ok(menu)),
            },
        );
    }

    /// 第一行「Notes」的分支名、以及点开后菜单里「drafts」那一项在面板里的位置（逻辑像素）。
    const BRANCH_LABEL: (f32, f32) = (130.0, 151.0);
    const DRAFTS_ITEM: (f32, f32) = (165.0, 293.0);

    #[test]
    fn clicking_the_branch_name_opens_a_menu_that_switches() {
        // 界面这条路的端到端：点分支名 → 菜单 → 选一项 → 引擎收到「切换到它」。
        let (mut app, engine, dir) = sample_app(true);
        let notes = crate::config::repo_id(Path::new(NOTES));
        seed_branches(&mut app, &notes, sample_branches());

        let _ = render_clicking(
            &mut app,
            false,
            460.0,
            560.0,
            &[BRANCH_LABEL, DRAFTS_ITEM],
        );

        // 样例仓库的路径是虚构的，所以切换会被拒绝——但拒绝的原因正好证明引擎收到的是这次切换。
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        loop {
            let st = engine.ledger.lock().unwrap().get(&notes).cloned();
            if st.as_ref().is_some_and(|st| !st.status.in_progress()) {
                assert_eq!(
                    st.unwrap().last_message.as_deref(),
                    Some("路径不存在"),
                    "引擎应当执行了切换并说明为什么没切成"
                );
                break;
            }
            assert!(std::time::Instant::now() < deadline, "30 秒内没有完成");
            std::thread::sleep(std::time::Duration::from_millis(30));
        }
        drop(app);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    #[ignore = "把界面渲染成图片到 target/snapshots/（README 的截图来自这里），并生成 exe 的图标 resources/app.ico"]
    fn render_snapshots() {
        let out = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join("snapshots");
        std::fs::create_dir_all(&out).unwrap();
        let id = |p: &str| crate::config::repo_id(Path::new(p));
        let panel = (460.0, 600.0);
        // 首页三张截图统一成这个高度：六行仓库正好填满，冲突详情也放得下。
        let hero = (460.0, 560.0);

        let (mut app, engine, _dir) = sample_app(true);

        // 总览：浅色、深色。
        shot(&mut app, &out, "overview-light", false, hero.0, hero.1);
        shot(&mut app, &out, "overview-dark", true, hero.0, hero.1);

        // 点第一行的分支名，弹出分支菜单。
        seed_branches(&mut app, &id(NOTES), sample_branches());
        shot_clicking(
            &mut app,
            &out,
            "branch-menu-light",
            false,
            hero.0,
            hero.1,
            &[BRANCH_LABEL],
        );
        // 有未提交的改动：分支项全部禁用，只留「贮藏改动」。
        let mut dirty = sample_branches();
        dirty.blocked = true;
        dirty.can_stash = true;
        seed_branches(&mut app, &id(NOTES), dirty);
        shot_clicking(
            &mut app,
            &out,
            "branch-menu-dirty-light",
            false,
            hero.0,
            hero.1,
            &[BRANCH_LABEL],
        );
        app.branch_lists.clear();

        // 拉取时产生冲突，交给编辑器解决。
        app.selected = Some(id(BLOG));
        engine.update_repo(&id(BLOG), |st| {
            st.status = Status::Conflict {
                files: vec![
                    "_posts/2026-01-01-hello.md".into(),
                    "_config.yml".into(),
                    "assets/css/main.css".into(),
                ],
            };
            st.last_message = Some("拉取时产生冲突".into());
        });
        shot(&mut app, &out, "conflict-light", false, hero.0, hero.1);
        shot(&mut app, &out, "conflict-dark", true, panel.0, panel.1);

        // 单个仓库的详情：下次自动同步的倒计时，以及各种操作。
        engine.update_repo(&id(BLOG), |st| {
            st.status = Status::Synced;
            st.last_message = Some("已推送".into());
        });
        app.selected = Some(id(DOTFILES));
        shot(&mut app, &out, "detail-light", false, panel.0, panel.1);

        // 有变化：一个正在推送，一个网络不通、等着重试。
        app.selected = None;
        engine.update_repo(&id(GITSYNC), |st| {
            st.status = Status::Syncing {
                step: "推送".into(),
            }
        });
        engine.update_repo(&id(REPORT), |st| {
            st.status = Status::Attention(Attention::Offline);
            st.last_message = Some("网络不通，稍后重试".into());
        });
        shot(&mut app, &out, "changes-light", false, panel.0, panel.1);

        // 对话框：添加仓库、设置。
        engine.update_repo(&id(GITSYNC), |st| st.status = Status::Synced);
        engine.update_repo(&id(REPORT), |st| {
            st.status = Status::Synced;
            st.last_message = Some("已拉取远程".into());
        });
        app.add = AddDraft {
            path: GITSYNC.into(),
            ..AddDraft::new(SyncMode::Snapshot)
        };
        app.add_probe = Some((
            PathBuf::from(GITSYNC),
            Ok(ProbeInfo {
                branch: Some("main".into()),
                upstream: Some("origin/main".into()),
                remote: Some("git@github.com:anylabrs/gitsync.git".into()),
                changed: 3,
            }),
        ));
        app.add_show = true;
        shot(&mut app, &out, "add-light", false, panel.0, panel.1);
        // 等添加对话框关完再打开设置，免得截到淡出的残影。
        app.add_close = true;
        let _ = render(&mut app, true, panel.0, panel.1);
        app.settings_open = true;
        shot(&mut app, &out, "settings-dark", true, panel.0, panel.1);
        drop(app);

        // 还没有仓库。
        let (mut empty, _engine, _dir) = sample_app(false);
        shot(&mut empty, &out, "empty-light", false, panel.0, panel.1);
        drop(empty);

        // 退出时的窗口。
        let (mut exit_app, _engine, _dir) = sample_app(false);
        exit_app.test_exit_view = true;
        exit_app.quit = QuitPhase::Working;
        shot(&mut exit_app, &out, "exit-light", false, 380.0, 190.0);

        // 应用图标的原始像素（RGBA，512×512）：转成带透明的 PNG 用在 README 里。
        let icon = app_icon(IconState::Normal, 512);
        std::fs::write(out.join("icon.rgba"), icon.rgba()).unwrap();

        // exe 的程序图标。构建时由 build.rs 嵌进可执行文件。
        let resources = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("resources");
        std::fs::create_dir_all(&resources).unwrap();
        write_ico(
            &resources.join("app.ico"),
            &[256, 128, 64, 48, 32, 24, 16],
        );
    }
}
