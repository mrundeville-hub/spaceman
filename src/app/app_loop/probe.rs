use std::{
    sync::mpsc::{self, Receiver, RecvTimeoutError, Sender},
    thread,
    time::{Duration, Instant, SystemTime},
};

use crate::{
    config::{Config, LabsConfig, MenuBarIcon},
    login_item,
    shortcuts::Shortcuts,
    swipe::{Fingers, SwipeThreshold},
};

/// How long a Launch at Login reading stays fresh. Each reading is an XPC round
/// trip to `smd`; Spaceman's own toggle reports its result directly, so the
/// probe only has to notice changes made in System Settings.
const LOGIN_STATUS_TTL: Duration = Duration::from_secs(30);

/// Main-thread settings read from `config.toml` at startup and whenever the
/// background probe notices a modified file. Passed as one struct from
/// `PreparedAgent` → `AppLoopInit` → `Probe` → `MainThreadAgent`.
#[derive(Clone, Debug, PartialEq)]
pub(in crate::app) struct RuntimeSettingsSnapshot {
    pub(in crate::app) hud: bool,
    pub(in crate::app) shortcuts: Shortcuts,
    pub(in crate::app) trackpad_swipe: bool,
    /// The scrolling layout: swipes scroll columns under the fingers.
    pub(in crate::app) strip_swipes: bool,
    pub(in crate::app) swipe_fingers: Fingers,
    pub(in crate::app) swipe_threshold: SwipeThreshold,
    pub(in crate::app) trackpad_swipe_suppress_scroll: bool,
    pub(in crate::app) menu_bar_icon: MenuBarIcon,
    pub(in crate::app) labs: LabsConfig,
    pub(in crate::app) pause_on_builtin_display: bool,
    /// A `title` or `title_contains` rule exists, so title changes matter at once.
    pub(in crate::app) title_rules: bool,
}

impl RuntimeSettingsSnapshot {
    pub(in crate::app) fn from_config(config: &Config) -> Self {
        let mut labs = config.labs();
        let strip_swipes = config.layout() == crate::config::LayoutMode::Scrolling;
        // The workspace picker would take the swipe from the columns.
        labs.swipe_scrub &= !strip_swipes;
        Self {
            hud: config.hud(),
            shortcuts: config.shortcuts().clone(),
            trackpad_swipe: config.trackpad_swipe(),
            strip_swipes,
            swipe_fingers: config.swipe_fingers(),
            swipe_threshold: config.trackpad_swipe_threshold(),
            trackpad_swipe_suppress_scroll: config.trackpad_swipe_suppress_scroll(),
            menu_bar_icon: config.menu_bar_icon(),
            labs,
            pause_on_builtin_display: config.pause_on_builtin_display(),
            title_rules: config.matches_titles(),
        }
    }

    fn load() -> Option<Self> {
        Config::load().ok().map(|config| Self::from_config(&config))
    }
}

/// Settings the agent polls but only the user changes. Reading them means an XPC
/// round trip to `smd` and file-system calls, each of which can stall for a
/// second or more while the disk or launchd is busy, so a background thread
/// reads them and the main thread only ever receives the results.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Probe {
    /// A fresh Launch at Login reading, present only when it changed or was
    /// asked for. A cached value never overwrites what the toggle reported.
    pub(super) launch_at_login: Option<Result<login_item::Status, String>>,
    /// True when `launch_at_login` came from an explicit Toggle/Set request
    /// rather than a background poll, so approval/failure messages reach the
    /// menu status line.
    pub(super) login_change_requested: bool,
    pub(super) config_stamp: Option<SystemTime>,
    /// The settings read for `config_stamp`, when that config loaded.
    pub(super) config: Option<RuntimeSettingsSnapshot>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum LoginRequest {
    Refresh,
    Toggle,
    Set(bool),
}

/// The probe thread's results, and a way to ask it for Launch at Login reads or
/// mutations off the main thread.
pub(super) struct Prober {
    pub(super) results: Receiver<Probe>,
    requests: Sender<LoginRequest>,
}

impl Prober {
    #[cfg(test)]
    pub(super) fn inert() -> Self {
        let (_sender, results) = mpsc::channel();
        let (requests, _request_rx) = mpsc::channel();
        Self { results, requests }
    }

    /// Re-reads Launch at Login now instead of waiting out `LOGIN_STATUS_TTL`.
    pub(super) fn refresh_login(&self) {
        // A stopped probe thread has nothing left to refresh.
        self.requests.send(LoginRequest::Refresh).unwrap_or(());
    }

    /// Toggles Launch at Login on the probe thread so `smd` XPC never stalls
    /// the main event loop. Returns `false` only if the probe thread stopped.
    pub(super) fn toggle_login(&self) -> bool {
        self.requests.send(LoginRequest::Toggle).is_ok()
    }

    /// Sets Launch at Login to `enabled` on the probe thread. Returns `false`
    /// only if the probe thread stopped.
    pub(super) fn set_login(&self, enabled: bool) -> bool {
        self.requests.send(LoginRequest::Set(enabled)).is_ok()
    }
}

/// What the probe thread last read.
#[derive(Default)]
struct ProbeState {
    config: Option<(Option<SystemTime>, Option<RuntimeSettingsSnapshot>)>,
    login: Option<(Instant, Result<login_item::Status, String>)>,
}

impl ProbeState {
    /// The probe to send, if anything changed. `forced` re-reads and reports
    /// the login status even when it is fresh and unchanged; `mutation_result`
    /// carries the outcome of an explicit Toggle/Set request executed on the
    /// probe thread.
    fn next(
        &mut self,
        now: Instant,
        forced: bool,
        mutation_result: Option<Result<login_item::Status, String>>,
        config_stamp: Option<SystemTime>,
        load_config: impl FnOnce() -> Option<RuntimeSettingsSnapshot>,
        login_status: impl FnOnce() -> Result<login_item::Status, String>,
    ) -> Option<Probe> {
        let (config_changed, read) = match self.config.take() {
            Some((stamp, read)) if stamp == config_stamp => (false, read),
            _ => (true, load_config()),
        };
        let config = read.clone();
        self.config = Some((config_stamp, read));
        let login_change_requested = mutation_result.is_some();
        let mut launch_at_login = None;
        if let Some(status) = mutation_result {
            if status.is_ok() {
                self.login = Some((now, status.clone()));
            } else {
                // Keep the underlying OS status as the baseline so the next TTL
                // poll does not overwrite UiLaunchAtLogin::Failed unless the OS
                // status actually changes.
                let baseline = self
                    .login
                    .take()
                    .map_or_else(login_status, |(_, prev)| prev);
                self.login = Some((now, baseline));
            }
            launch_at_login = Some(status);
        } else {
            let login_due = forced
                || self.login.as_ref().is_none_or(|(read_at, _)| {
                    now.saturating_duration_since(*read_at) >= LOGIN_STATUS_TTL
                });
            if login_due {
                let status = login_status();
                let changed = self.login.as_ref().is_none_or(|(_, last)| *last != status);
                if forced || changed {
                    launch_at_login = Some(status.clone());
                }
                self.login = Some((now, status));
            }
        }
        (config_changed || launch_at_login.is_some()).then_some(Probe {
            launch_at_login,
            login_change_requested,
            config_stamp,
            config,
        })
    }
}

/// Sends a [`Probe`] whenever one changes, checking every `interval`. The thread
/// ends when the [`Prober`] is dropped.
pub(super) fn spawn(interval: Duration) -> Prober {
    let (sender, results) = mpsc::channel();
    let (requests, request_rx) = mpsc::channel();
    let spawned = thread::Builder::new()
        .name("spaceman-probe".into())
        .spawn(move || {
            let mut state = ProbeState::default();
            let mut forced = false;
            let mut mutation_result = None;
            loop {
                let probe = objc2::rc::autoreleasepool(|_| {
                    state.next(
                        Instant::now(),
                        forced,
                        mutation_result.take(),
                        crate::config::modified(),
                        RuntimeSettingsSnapshot::load,
                        login_item::status,
                    )
                });
                if let Some(probe) = probe
                    && sender.send(probe).is_err()
                {
                    return;
                }
                forced = false;
                let first = match request_rx.recv_timeout(interval) {
                    Ok(request) => request,
                    Err(RecvTimeoutError::Timeout) => continue,
                    Err(RecvTimeoutError::Disconnected) => return,
                };
                // Drain queued requests in arrival order: coalesce refreshes,
                // apply explicit Toggle/Set mutations sequentially, and report
                // the final state.
                let mut batch = vec![first];
                while let Ok(next_request) = request_rx.try_recv() {
                    batch.push(next_request);
                }
                objc2::rc::autoreleasepool(|_| {
                    for request in batch {
                        match request {
                            LoginRequest::Refresh => forced = true,
                            LoginRequest::Toggle => mutation_result = Some(login_item::toggle()),
                            LoginRequest::Set(enabled) => {
                                mutation_result = Some(login_item::set(enabled));
                            }
                        }
                    }
                });
            }
        });
    if let Err(error) = spawned {
        log_event!("settings probe unavailable: {error}");
    }
    Prober { results, requests }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use super::*;

    fn next(
        state: &mut ProbeState,
        now: Instant,
        forced: bool,
        reads: &Cell<u32>,
        status: login_item::Status,
    ) -> Option<Probe> {
        state.next(
            now,
            forced,
            None,
            None,
            || Some(read(true)),
            || {
                reads.set(reads.get() + 1);
                Ok(status)
            },
        )
    }

    #[test]
    fn login_status_is_read_once_per_ttl() {
        let reads = Cell::new(0);
        let mut state = ProbeState::default();
        let start = Instant::now();
        let first = next(
            &mut state,
            start,
            false,
            &reads,
            login_item::Status::Disabled,
        );
        assert_eq!(
            first.and_then(|probe| probe.launch_at_login),
            Some(Ok(login_item::Status::Disabled))
        );
        for second in 1..30 {
            let at = start + Duration::from_secs(second);
            let probe = next(&mut state, at, false, &reads, login_item::Status::Disabled);
            assert_eq!(probe, None);
        }
        assert_eq!(reads.get(), 1);
        let at = start + LOGIN_STATUS_TTL;
        let probe = next(&mut state, at, false, &reads, login_item::Status::Enabled);
        assert_eq!(reads.get(), 2);
        assert_eq!(
            probe.and_then(|probe| probe.launch_at_login),
            Some(Ok(login_item::Status::Enabled))
        );
    }

    #[test]
    fn forced_refresh_reads_and_reports_even_when_fresh() {
        let reads = Cell::new(0);
        let mut state = ProbeState::default();
        let start = Instant::now();
        let status = login_item::Status::RequiresApproval;
        next(&mut state, start, false, &reads, status);
        let probe = next(&mut state, start, true, &reads, status);
        assert_eq!(reads.get(), 2);
        assert_eq!(
            probe.and_then(|probe| probe.launch_at_login),
            Some(Ok(status))
        );
    }

    #[test]
    fn config_changes_never_carry_a_cached_login_status() {
        let reads = Cell::new(0);
        let mut state = ProbeState::default();
        let start = Instant::now();
        next(
            &mut state,
            start,
            false,
            &reads,
            login_item::Status::Disabled,
        );
        let stamp = Some(SystemTime::UNIX_EPOCH);
        let probe = state.next(
            start,
            false,
            None,
            stamp,
            || Some(read(false)),
            || unreachable!("login status is still fresh"),
        );
        let probe = probe.expect("config changed");
        assert_eq!(probe.launch_at_login, None);
        let cfg = probe.config.expect("config snapshot present");
        assert!(!cfg.hud);
        assert_eq!(cfg.shortcuts, Shortcuts::default());
        assert!(cfg.trackpad_swipe);
        assert_eq!(cfg.swipe_fingers, Fingers::Three);
        assert_eq!(cfg.swipe_threshold, SwipeThreshold::SHORT);
        assert!(cfg.trackpad_swipe_suppress_scroll);
        assert_eq!(cfg.menu_bar_icon, MenuBarIcon::Full);
        assert_eq!(cfg.labs, LabsConfig::default());
        assert!(!cfg.pause_on_builtin_display);
        assert!(!probe.login_change_requested);
    }

    #[test]
    fn explicit_login_mutation_reports_requested_and_refreshes_ttl() {
        let mut state = ProbeState::default();
        let start = Instant::now();
        let probe = state
            .next(
                start,
                false,
                Some(Ok(login_item::Status::Enabled)),
                None,
                || Some(read(true)),
                || unreachable!("mutation supplies the fresh status"),
            )
            .expect("mutation emits a probe");
        assert!(probe.login_change_requested);
        assert_eq!(probe.launch_at_login, Some(Ok(login_item::Status::Enabled)));
        // Follow-up tick within TTL skips redundant smd reads.
        let follow = state.next(
            start + Duration::from_secs(5),
            false,
            None,
            None,
            || Some(read(true)),
            || unreachable!("TTL should still be fresh after mutation"),
        );
        assert_eq!(follow, None);
    }

    #[test]
    fn failed_login_mutation_preserves_os_baseline_across_ttl() {
        let mut state = ProbeState::default();
        let start = Instant::now();
        let _ = state.next(
            start,
            false,
            None,
            None,
            || Some(read(true)),
            || Ok(login_item::Status::Disabled),
        );
        let failed = state
            .next(
                start + Duration::from_secs(1),
                false,
                Some(Err("smd error".into())),
                None,
                || Some(read(true)),
                || unreachable!("existing OS baseline is kept"),
            )
            .expect("failed mutation emits probe");
        assert!(failed.login_change_requested);
        assert_eq!(failed.launch_at_login, Some(Err("smd error".into())));
        // When TTL later expires and OS status is still Disabled, do not emit
        // a background probe that would erase UiLaunchAtLogin::Failed.
        let after_ttl = state.next(
            start + Duration::from_secs(1) + LOGIN_STATUS_TTL,
            false,
            None,
            None,
            || Some(read(true)),
            || Ok(login_item::Status::Disabled),
        );
        assert_eq!(after_ttl, None);
    }

    fn read(hud: bool) -> RuntimeSettingsSnapshot {
        RuntimeSettingsSnapshot {
            hud,
            shortcuts: Shortcuts::default(),
            trackpad_swipe: true,
            strip_swipes: false,
            swipe_fingers: Fingers::Three,
            swipe_threshold: if hud {
                SwipeThreshold::NORMAL
            } else {
                SwipeThreshold::SHORT
            },
            trackpad_swipe_suppress_scroll: true,
            menu_bar_icon: MenuBarIcon::Full,
            labs: LabsConfig::default(),
            pause_on_builtin_display: false,
            title_rules: false,
        }
    }
}
