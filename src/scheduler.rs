//! 调度线程：登录后的首次同步、定时同步、失败后的重试。
//!
//! 睡到「下一个到期时刻」才醒来（单次最多睡 [`TICK`]），期间配置或台账一变就被叫醒
//! 重新计算。所以到期后一秒内就会触发，改了间隔也立刻生效，界面还能准确显示
//! 下一次同步在什么时候。

use std::sync::Arc;
use std::time::Duration;

use crate::config::{RepoConfig, Settings};
use crate::engine::{Engine, Reason};
use crate::log_info;
use crate::state::{self, RepoState};

/// 登录后等这么久再做首次同步（等网络、VPN 就绪）。
pub const BOOT_DELAY: u64 = 20;
/// 复查设置的最长间隔。正常情况下到点即醒，不会等满这么久。
pub const TICK: Duration = Duration::from_secs(15);

#[derive(Clone, Copy, Debug)]
pub struct Timing {
    pub boot_delay: u64,
    pub tick: Duration,
    /// 测试用：把间隔换成固定的秒数，不用设置里的分钟数。
    pub interval_override: Option<u64>,
}

impl Default for Timing {
    fn default() -> Self {
        Self {
            boot_delay: BOOT_DELAY,
            tick: TICK,
            interval_override: None,
        }
    }
}

pub fn spawn(engine: Arc<Engine>) {
    spawn_with(engine, Timing::default());
}

pub fn spawn_with(engine: Arc<Engine>, timing: Timing) {
    std::thread::Builder::new()
        .name("gitsync-scheduler".into())
        .spawn(move || run(engine, timing))
        .expect("spawn scheduler");
}

/// 这个仓库此刻是否参与自动同步。
pub fn eligible(repo: &RepoConfig, st: &RepoState) -> bool {
    repo.auto_sync
        && !st.paused_by_user
        && !st.auto_paused_now()
        && !st.status.blocks_auto()
        && !st.status.in_progress()
}

/// 下一次自动同步的时间（unix 秒）。只对参与自动同步的仓库有意义。
///
/// 有待补推的立刻做；已经排了重试就按重试时间；否则是「上次同步（没成功过则是上次尝试）
/// + 间隔」。从没同步过的立刻做。
pub fn next_auto_at(st: &RepoState, now: u64, interval: u64) -> u64 {
    if st.pending_push {
        return now;
    }
    if let Some(t) = st.next_retry {
        return t;
    }
    st.last_sync
        .or(st.last_attempt)
        .map_or(now, |t| t.saturating_add(interval))
}

/// 此刻是否该为这个仓库做自动同步。
pub fn due(repo: &RepoConfig, st: &RepoState, now: u64, interval: u64) -> bool {
    eligible(repo, st) && next_auto_at(st, now, interval) <= now
}

/// 距离某个时刻还有多久，用于「下次自动同步 …」。
pub fn countdown(secs: u64) -> String {
    match secs {
        0..=59 => format!("{secs} 秒后"),
        60..=3599 => format!("{} 分钟后", (secs + 30) / 60),
        _ => {
            let hours = secs / 3600;
            let minutes = (secs % 3600) / 60;
            if minutes == 0 {
                format!("{hours} 小时后")
            } else {
                format!("{hours} 小时 {minutes} 分钟后")
            }
        }
    }
}

fn run(engine: Arc<Engine>, timing: Timing) {
    let started = state::now();
    let kicker = engine.scheduler_kick();
    let mut boot_done = false;
    let mut seen = *kicker.0.lock().unwrap();

    loop {
        let now = state::now();
        // 下一次必须醒来的时刻（unix 秒）。
        let mut wake_at: Option<u64> = None;

        // 1) 登录后的首次同步。
        let mut boot_pending = false;
        if !boot_done {
            let cfg = engine.cfg.lock().unwrap().clone();
            let wants = cfg.settings.sync_on_login && cfg.repos.iter().any(|r| r.sync_on_login);
            if !wants {
                boot_done = true;
            } else if now >= started + timing.boot_delay {
                boot_done = true;
                let n = engine.sync_selected(Reason::Boot, |repo, st| {
                    repo.sync_on_login
                        && !st.paused_by_user
                        && !st.status.blocks_auto()
                        && !st.status.in_progress()
                });
                log_info!("登录后首次同步：{n} 个仓库");
            } else {
                wake_at = Some(started + timing.boot_delay);
                boot_pending = true;
            }
        }

        // 2) 定时同步：到期的入队，并记下最近的下一个到期时刻。
        //    登录后的首次同步还没做时不抢跑：那段时间是留给网络就绪的。
        let settings: Settings = engine.cfg.lock().unwrap().settings.clone();
        if settings.auto_sync && !boot_pending {
            let interval = timing
                .interval_override
                .unwrap_or_else(|| settings.interval_secs());
            let entries: Vec<(RepoConfig, RepoState)> = {
                let cfg = engine.cfg.lock().unwrap().clone();
                let ledger = engine.ledger.lock().unwrap();
                cfg.repos
                    .iter()
                    .map(|r| (r.clone(), ledger.get(&r.id()).cloned().unwrap_or_default()))
                    .collect()
            };
            let mut due_ids: Vec<String> = Vec::new();
            for (repo, st) in &entries {
                if !due(repo, st, now, interval) {
                    // 不参与的仓库不排期；参与的记下它下次到期的时间。
                    if eligible(repo, st) {
                        let at = next_auto_at(st, now, interval);
                        wake_at = Some(wake_at.map_or(at, |w| w.min(at)));
                    }
                    continue;
                }
                due_ids.push(repo.id());
            }
            if !due_ids.is_empty() {
                log_info!("定时同步：{} 个仓库到期", due_ids.len());
                engine.sync_selected(Reason::Auto, |repo, _st| due_ids.contains(&repo.id()));
            }
        }

        // 3) 睡到下一个到期时刻；期间配置或台账一变就被叫醒。
        let sleep = wake_at
            .map(|t| Duration::from_secs(t.saturating_sub(now).max(1)))
            .unwrap_or(timing.tick)
            .min(timing.tick);
        let (guard, _) = kicker
            .1
            .wait_timeout_while(kicker.0.lock().unwrap(), sleep, |count| *count == seen)
            .expect("调度器等待失败");
        seen = *guard;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::SyncMode;
    use crate::state::{Attention, Status};
    use std::path::PathBuf;

    fn repo() -> RepoConfig {
        RepoConfig {
            path: PathBuf::from(r"D:\x"),
            mode: SyncMode::Commit,
            ..Default::default()
        }
    }

    fn synced_at(t: u64) -> RepoState {
        RepoState {
            status: Status::Synced,
            last_sync: Some(t),
            last_attempt: Some(t),
            ..Default::default()
        }
    }

    #[test]
    fn next_sync_is_one_interval_after_the_last() {
        let (r, st) = (repo(), synced_at(1000));
        assert_eq!(next_auto_at(&st, 1000, 300), 1300);
        assert!(!due(&r, &st, 1000, 300));
        assert!(!due(&r, &st, 1299, 300));
        assert!(due(&r, &st, 1300, 300));
        // 改小间隔后马上到期。
        assert!(due(&r, &st, 1100, 60));
    }

    #[test]
    fn never_synced_or_pending_push_is_due_now() {
        let r = repo();
        let fresh = RepoState::default();
        assert!(due(&r, &fresh, 500, 3600), "从没同步过的立刻做");

        // 失败过但没成功过：按上次尝试的时间算。
        let tried = RepoState {
            status: Status::Dirty,
            last_attempt: Some(500),
            ..Default::default()
        };
        assert_eq!(next_auto_at(&tried, 500, 300), 800);

        let mut pending = synced_at(1000);
        pending.pending_push = true;
        assert!(due(&r, &pending, 1001, 3600), "有待补推的立刻做");
    }

    #[test]
    fn scheduled_retry_wins_over_the_interval() {
        let mut st = synced_at(1000);
        st.next_retry = Some(1030);
        assert_eq!(next_auto_at(&st, 1005, 3600), 1030);
        assert!(!due(&repo(), &st, 1029, 3600));
        assert!(due(&repo(), &st, 1030, 3600));
    }

    #[test]
    fn blocked_or_paused_repos_are_never_due() {
        let r = repo();
        let mut paused = synced_at(0);
        paused.paused_by_user = true;
        assert!(!due(&r, &paused, 100_000, 60));

        let conflict = RepoState {
            status: Status::Conflict {
                files: vec!["a".into()],
            },
            last_sync: Some(0),
            ..Default::default()
        };
        assert!(!due(&r, &conflict, 100_000, 60));

        let missing = RepoState {
            status: Status::Attention(Attention::Missing),
            last_sync: Some(0),
            ..Default::default()
        };
        assert!(!due(&r, &missing, 100_000, 60));

        let syncing = RepoState {
            status: Status::Syncing {
                step: "推送".into(),
            },
            last_sync: Some(0),
            ..Default::default()
        };
        assert!(!due(&r, &syncing, 100_000, 60));

        let mut off = repo();
        off.auto_sync = false;
        assert!(!due(&off, &synced_at(0), 100_000, 60));
    }

    #[test]
    fn retry_backoff_never_exceeds_the_configured_interval() {
        let mut st = RepoState::default();
        for _ in 0..8 {
            st.schedule_retry_capped(60);
        }
        let delay = st.next_retry.unwrap() - state::now();
        assert!(delay <= 60, "第 8 次失败后的重试延迟是 {delay} 秒");
        assert_eq!(st.failures, 8);

        let mut slow = RepoState::default();
        for _ in 0..3 {
            slow.schedule_retry_capped(3600);
        }
        assert_eq!(slow.next_retry.unwrap() - state::now(), 300);
    }

    #[test]
    fn countdown_wording() {
        assert_eq!(countdown(0), "0 秒后");
        assert_eq!(countdown(42), "42 秒后");
        assert_eq!(countdown(60), "1 分钟后");
        assert_eq!(countdown(119), "2 分钟后");
        assert_eq!(countdown(3600), "1 小时后");
        assert_eq!(countdown(5400), "1 小时 30 分钟后");
    }
}
