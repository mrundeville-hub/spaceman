use super::{state_writer::StateWriter, *};

#[derive(serde::Deserialize, serde::Serialize)]
pub(super) struct ParkedWindows(
    #[serde(with = "crate::serde_map")] pub(super) HashMap<crate::PhysicalWindowId, crate::Rect>,
);

#[derive(serde::Serialize)]
struct ParkedWindowsRef<'a>(
    #[serde(with = "crate::serde_map")] &'a HashMap<crate::PhysicalWindowId, crate::Rect>,
);

/// Sorts `items` back to front by `order`, the on-screen window IDs front-most first
/// ([`WorkspaceBackend::onscreen_window_order`]). Items `order` leaves out go to the very back;
/// the sort is stable, so items of one rank keep their order.
pub(super) fn sort_back_to_front<T>(items: &mut [T], order: &[u32], window_id: impl Fn(&T) -> u32) {
    let rank: HashMap<u32, usize> = order
        .iter()
        .enumerate()
        .map(|(rank, id)| (*id, rank))
        .collect();
    items.sort_by_key(|item| {
        std::cmp::Reverse(rank.get(&window_id(item)).copied().unwrap_or(usize::MAX))
    });
}

pub(super) trait WorkspaceBackend {
    /// The worker's clock. Parking's settle, retry and exemption windows read
    /// time only through it, so tests can step it instead of sleeping.
    fn now(&self) -> Instant;
    /// Waits `duration` on the worker's clock: a real sleep on the Mac, a step
    /// of virtual time in tests.
    fn pause(&mut self, duration: Duration) {
        thread::sleep(duration);
    }
    /// Newer input is waiting for the worker.
    fn input_waiting(&self) -> bool {
        false
    }
    /// Whether windows jump where nobody's fingers move them: the system's Reduce motion.
    fn reduces_motion(&self) -> bool {
        false
    }
    /// What slides windows as a strip scrolls.
    fn glider(&mut self) -> Option<&mut dyn strip::Glider> {
        None
    }
    fn snapshot(
        &mut self,
        cycle: u64,
        outputs: &macos::DisplayOutputs,
    ) -> Result<crate::NativeObservation, String>;
    /// [`Self::snapshot`] for a cycle `cancelled` may stop: `Ok(None)` once it is
    /// raised. Under load each app's Accessibility reads can wait out their
    /// timeouts, so newer input must not wait for every app to be read.
    fn snapshot_unless_cancelled(
        &mut self,
        cycle: u64,
        outputs: &macos::DisplayOutputs,
        cancelled: &AtomicBool,
    ) -> Result<Option<crate::NativeObservation>, String> {
        let observation = self.snapshot(cycle, outputs)?;
        Ok((!cancelled.load(Ordering::Acquire)).then_some(observation))
    }
    fn is_process_running(&mut self, app: &AppInstanceId) -> bool;
    /// True only when a visible app successfully reports an empty AXWindows list.
    fn confirms_no_windows(&mut self, app: &AppInstanceId) -> bool;
    /// True only when the window's app is hidden or the window is minimized.
    fn confirms_set_aside(&mut self, window: &crate::PhysicalWindowId) -> bool;
    /// True only when the window is in macOS native fullscreen.
    fn confirms_native_fullscreen(&mut self, _window: &crate::PhysicalWindowId) -> bool {
        false
    }
    /// True only when any window of `app` (including a floating or uncached HTML5 video
    /// fullscreen window) is in macOS native fullscreen (#1000).
    fn confirms_app_native_fullscreen(&mut self, _app: &AppInstanceId) -> bool {
        false
    }
    fn apply_observed(
        &mut self,
        placements: &[crate::Placement],
        settings: &Settings,
        cancelled: &AtomicBool,
    ) -> Vec<macos::ApplyResult> {
        self.apply_managed(placements, settings, cancelled)
    }
    fn frame(
        &mut self,
        window: &crate::PhysicalWindowId,
    ) -> Result<crate::Rect, macos::WindowAccessError>;
    /// Visible-alpha window-server entries on layers 0, 3, and 8 of the applications in `pids`,
    /// for off-screen modal rescue.
    fn modal_window_candidates(
        &mut self,
        _pids: &HashSet<i32>,
    ) -> Option<Vec<macos::ModalWindowCandidate>> {
        None
    }
    /// Frame and layer of `window` if it is visible-alpha on a modal-rescue layer (0, 3, 8).
    fn modal_window_frame(
        &mut self,
        window: &crate::PhysicalWindowId,
    ) -> Option<(crate::Rect, i64)> {
        self.window_server_frame(window).map(|frame| (frame, 0))
    }
    /// Whether an off-screen unmanaged window is a genuine visible, movable, non-minimized,
    /// non-ignored `AXWindow` (not a hidden popup or zero-alpha helper, #894).
    fn is_rescuable_offscreen_window(
        &mut self,
        window: &crate::PhysicalWindowId,
    ) -> Result<bool, macos::WindowAccessError> {
        if self.confirms_set_aside(window) || self.confirms_native_fullscreen(window) {
            return Ok(false);
        }
        match self.frame(window) {
            Ok(_) => Ok(true),
            Err(macos::WindowAccessError::Gone) => Ok(false),
            Err(macos::WindowAccessError::Unavailable) => {
                Err(macos::WindowAccessError::Unavailable)
            }
        }
    }
    /// Authoritative window-server frame, immune to stale Accessibility reads.
    fn window_server_frame(&mut self, window: &crate::PhysicalWindowId) -> Option<crate::Rect>;
    /// Authoritative window-server frames for all windows in one snapshot.
    /// Use for per-cycle checks instead of repeated single-window queries.
    fn window_server_frames(&mut self) -> Option<HashMap<u32, crate::Rect>>;
    /// Authoritative window-server frames that include those of `windows`, much cheaper than
    /// all of them. A window missing here is missing from the full list too.
    fn window_server_frames_of(
        &mut self,
        _windows: &[crate::PhysicalWindowId],
    ) -> Option<HashMap<u32, crate::Rect>> {
        self.window_server_frames()
    }
    /// Window-server frames for windows currently on screen; proves a window
    /// still exists when an Accessibility snapshot omits it.
    fn onscreen_window_frames(&mut self) -> Option<HashMap<u32, crate::Rect>>;
    /// On-screen window-server IDs, front-most first.
    fn onscreen_window_order(&mut self) -> Option<Vec<u32>>;
    /// The running application instance owning each of `window_ids`, per the window server.
    /// For the rare window no observation covers; windows it cannot attribute, and windows off
    /// the normal layer (always-on-top windows observation ignores), are left out.
    fn window_owners(&mut self, window_ids: &HashSet<u32>) -> HashMap<u32, AppInstanceId>;
    /// The bundle ID and title rules match `window` by, for a window no observation lists.
    fn window_rule_probe(
        &mut self,
        _window: &crate::PhysicalWindowId,
    ) -> Option<macos::WindowRuleProbe> {
        None
    }
    fn set_position(
        &mut self,
        window: &crate::PhysicalWindowId,
        target: crate::Rect,
    ) -> macos::ApplyOutcome;
    /// Move a parked `window` back to its recovery frame, size included; see
    /// [`macos::set_restore_frame`].
    fn set_restore_frame(
        &mut self,
        window: &crate::PhysicalWindowId,
        target: crate::Rect,
    ) -> macos::ApplyOutcome {
        self.set_position(window, target)
    }
    /// Move a floating `window` to `target`, size included, as
    /// [`macos::set_restore_frame`] does for a parked one. Apps may clamp the
    /// size; the position confirms the write.
    fn set_float_frame(
        &mut self,
        window: &crate::PhysicalWindowId,
        target: crate::Rect,
    ) -> macos::ApplyOutcome {
        self.set_restore_frame(window, target)
    }
    /// Move `window` to a parked position; see [`macos::set_parked_position`].
    fn set_parked_position(
        &mut self,
        window: &crate::PhysicalWindowId,
        target: crate::Rect,
    ) -> macos::ApplyOutcome {
        self.set_position(window, target)
    }
    fn focused_window(&mut self) -> Option<crate::PhysicalWindowId>;
    fn frontmost_application(&mut self) -> Option<AppInstanceId>;
    /// Whether the frontmost app's focus is Finder's desktop (a desktop item
    /// selected), which no window stands for (#991).
    fn frontmost_focus_is_desktop(&mut self) -> bool {
        false
    }
    /// Recent user input timing, for focus-follow logs and to tell a late app
    /// handoff from the user's own focus change (#737).
    fn recent_input(&mut self) -> Option<macos::RecentInput> {
        None
    }
    /// When macOS last changed the active Space (a desktop or fullscreen slide).
    fn active_space_changed_at(&mut self) -> Option<Instant> {
        None
    }
    /// When macOS last unhid an application (`NSWorkspaceDidUnhideApplicationNotification`).
    fn application_unhidden_at(&mut self) -> Option<Instant> {
        None
    }
    /// Whether `window_server_frames` lists every ordinary WindowServer window,
    /// ordered-out native tabs included (`CGWindowListOption::OptionAll`).
    fn tracks_all_window_ids(&self) -> bool {
        false
    }
    /// Whether every display is asleep (closed lid, display sleep, background wake).
    fn displays_asleep(&self) -> bool {
        false
    }
    /// Whether the lock screen is frontmost: Accessibility misses app windows behind it.
    fn screen_locked(&self) -> bool {
        false
    }
    /// When three or four fingers last touched the trackpad: a desktop swipe
    /// shows the arriving Space before macOS reports a change (#513).
    fn space_gesture_at(&mut self) -> Option<Instant> {
        None
    }
    /// Whether Mission Control, App Exposé, or Show Desktop is currently on screen.
    fn mission_control_active(&mut self, _outputs: &macos::DisplayOutputs) -> bool {
        false
    }
    /// When Mission Control, App Exposé, or Show Desktop was last seen on screen.
    fn mission_control_at(&mut self) -> Option<Instant> {
        None
    }
    fn raise_window(&mut self, window: &crate::PhysicalWindowId) -> bool;
    fn focus_window(&mut self, window: &crate::PhysicalWindowId) -> bool;
    /// Whether the key `window` currently holds more than one native tab.
    fn window_has_multiple_tabs(&mut self, _window: &crate::PhysicalWindowId) -> bool {
        false
    }
    /// Presses the app's "Move Tab to New Window" for its focused `window`.
    fn detach_tab(&mut self, window: &crate::PhysicalWindowId) -> macos::TabDetachResult;
    /// Launches or reopens the macOS application with `bundle_id` without blocking.
    fn launch_application(&mut self, _bundle_id: &str) -> bool {
        false
    }
    fn pointer_location(&mut self) -> Option<(i32, i32)> {
        None
    }
    /// The window focus follows mouse may focus at `point` now (the front-most
    /// ordinary window there); see [`macos::hover_window_at`].
    fn hover_window_at(
        &mut self,
        _point: (i32, i32),
        _outputs: &macos::DisplayOutputs,
    ) -> Option<u32> {
        None
    }
    fn mouse_down(&mut self) -> bool {
        false
    }
    /// Whether any mouse button (not only the left) is held; a pointer warp waits for none.
    fn any_mouse_button_down(&mut self) -> bool {
        self.mouse_down()
    }
    fn warp_pointer(&mut self, _point: (i32, i32)) -> bool {
        false
    }
    fn apply_managed(
        &mut self,
        placements: &[crate::Placement],
        settings: &Settings,
        cancelled: &AtomicBool,
    ) -> Vec<macos::ApplyResult>;
    fn apply_managed_during_drag(
        &mut self,
        placements: &[crate::Placement],
        settings: &Settings,
        dragged: &crate::PhysicalWindowId,
        cancelled: &AtomicBool,
    ) -> Vec<macos::ApplyResult>;
    fn persist_parked(
        &mut self,
        parked: &HashMap<crate::PhysicalWindowId, crate::Rect>,
    ) -> Result<(), String>;
    fn persist_workspace_state(
        &mut self,
        state: &crate::workspace::WorkspaceState,
    ) -> Result<(), String>;
    fn persist_window_memory(
        &mut self,
        memory: &crate::window_memory::WindowMemory,
    ) -> Result<(), String>;
    fn persist_workspace_monitor(
        &mut self,
        workspace: WorkspaceId,
        selector: &DisplaySelector,
    ) -> Result<(), String>;
    /// Best-effort diagnostics; a journal failure never affects management.
    fn journal(&mut self, line: &crate::journal::JournalLine);
    /// Waits briefly for state written in the background to reach the disk.
    fn flush_state(&mut self) {}
}

pub(super) struct MacWorkspaceBackend {
    writer: StateWriter,
    presenter: macos::InteractivePresenter,
}

impl MacWorkspaceBackend {
    pub(super) fn new() -> Self {
        Self {
            writer: StateWriter::spawn(),
            presenter: macos::InteractivePresenter::new(),
        }
    }

    fn write_later(
        &self,
        path: Option<PathBuf>,
        value: &impl serde::Serialize,
        state: &'static str,
        owner_only: bool,
    ) -> Result<(), String> {
        let path = path.ok_or("HOME is unavailable")?;
        let bytes = serde_json::to_vec(value)
            .map_err(|error| format!("failed to serialize {state} state: {error}"))?;
        if owner_only {
            self.writer.write_owner_only(path, bytes, state);
        } else {
            self.writer.write(path, bytes, state);
        }
        Ok(())
    }
}

impl WorkspaceBackend for MacWorkspaceBackend {
    fn now(&self) -> Instant {
        Instant::now()
    }

    fn input_waiting(&self) -> bool {
        strip::INPUT_WAITING.load(Ordering::Acquire)
    }

    fn reduces_motion(&self) -> bool {
        strip::reduces_motion()
    }

    fn glider(&mut self) -> Option<&mut dyn strip::Glider> {
        Some(&mut self.presenter)
    }

    fn snapshot(
        &mut self,
        cycle: u64,
        outputs: &macos::DisplayOutputs,
    ) -> Result<crate::NativeObservation, String> {
        macos::snapshot_in_outputs(cycle, outputs).map_err(|error| error.to_string())
    }

    fn snapshot_unless_cancelled(
        &mut self,
        cycle: u64,
        outputs: &macos::DisplayOutputs,
        cancelled: &AtomicBool,
    ) -> Result<Option<crate::NativeObservation>, String> {
        // Checked before each app, so a cancelled cycle waits for one app's reads at most.
        match macos::snapshot_in_outputs_while(cycle, outputs, || {
            !cancelled.load(Ordering::Acquire)
        }) {
            Ok(observation) => Ok(Some(observation)),
            Err(macos::SnapshotError::Cancelled) => Ok(None),
            Err(error) => Err(error.to_string()),
        }
    }

    fn confirms_no_windows(&mut self, app: &AppInstanceId) -> bool {
        macos::confirms_no_windows(app)
    }

    fn confirms_set_aside(&mut self, window: &crate::PhysicalWindowId) -> bool {
        macos::confirms_set_aside(window)
    }

    fn confirms_native_fullscreen(&mut self, window: &crate::PhysicalWindowId) -> bool {
        macos::confirms_native_fullscreen(window)
    }

    fn confirms_app_native_fullscreen(&mut self, app: &AppInstanceId) -> bool {
        macos::confirms_app_native_fullscreen(app)
    }

    fn is_process_running(&mut self, app: &AppInstanceId) -> bool {
        macos::is_process_incarnation_running(app)
    }

    fn frame(
        &mut self,
        window: &crate::PhysicalWindowId,
    ) -> Result<crate::Rect, macos::WindowAccessError> {
        macos::frame(window)
    }

    fn modal_window_candidates(
        &mut self,
        pids: &HashSet<i32>,
    ) -> Option<Vec<macos::ModalWindowCandidate>> {
        macos::modal_window_candidates(pids)
    }

    fn modal_window_frame(
        &mut self,
        window: &crate::PhysicalWindowId,
    ) -> Option<(crate::Rect, i64)> {
        macos::modal_window_frame(window)
    }

    fn is_rescuable_offscreen_window(
        &mut self,
        window: &crate::PhysicalWindowId,
    ) -> Result<bool, macos::WindowAccessError> {
        macos::is_rescuable_offscreen_window(window)
    }

    fn window_server_frame(&mut self, window: &crate::PhysicalWindowId) -> Option<crate::Rect> {
        macos::window_server_frame(window)
    }

    fn window_server_frames(&mut self) -> Option<HashMap<u32, crate::Rect>> {
        macos::window_server_frames()
    }

    fn window_server_frames_of(
        &mut self,
        windows: &[crate::PhysicalWindowId],
    ) -> Option<HashMap<u32, crate::Rect>> {
        macos::window_server_frames_of(windows)
    }

    fn onscreen_window_frames(&mut self) -> Option<HashMap<u32, crate::Rect>> {
        macos::onscreen_window_frames()
    }

    fn onscreen_window_order(&mut self) -> Option<Vec<u32>> {
        macos::onscreen_window_order()
    }

    fn window_owners(&mut self, window_ids: &HashSet<u32>) -> HashMap<u32, AppInstanceId> {
        macos::window_owners(window_ids)
    }

    fn window_rule_probe(
        &mut self,
        window: &crate::PhysicalWindowId,
    ) -> Option<macos::WindowRuleProbe> {
        macos::window_rule_probe(window)
    }

    fn set_position(
        &mut self,
        window: &crate::PhysicalWindowId,
        target: crate::Rect,
    ) -> macos::ApplyOutcome {
        macos::set_position_only(window, target)
    }

    fn set_restore_frame(
        &mut self,
        window: &crate::PhysicalWindowId,
        target: crate::Rect,
    ) -> macos::ApplyOutcome {
        macos::set_restore_frame(window, target)
    }

    fn set_parked_position(
        &mut self,
        window: &crate::PhysicalWindowId,
        target: crate::Rect,
    ) -> macos::ApplyOutcome {
        macos::set_parked_position(window, target)
    }

    fn focused_window(&mut self) -> Option<crate::PhysicalWindowId> {
        macos::focused_window()
    }

    fn frontmost_application(&mut self) -> Option<AppInstanceId> {
        macos::frontmost_application()
    }

    fn frontmost_focus_is_desktop(&mut self) -> bool {
        macos::frontmost_focus_is_desktop()
    }

    fn recent_input(&mut self) -> Option<macos::RecentInput> {
        Some(macos::recent_input())
    }

    fn active_space_changed_at(&mut self) -> Option<Instant> {
        macos::last_active_space_change()
    }

    fn application_unhidden_at(&mut self) -> Option<Instant> {
        macos::spaces::last_application_unhide()
    }

    fn tracks_all_window_ids(&self) -> bool {
        true
    }

    fn displays_asleep(&self) -> bool {
        macos::displays_asleep()
    }

    fn screen_locked(&self) -> bool {
        macos::is_screen_locked()
    }

    fn space_gesture_at(&mut self) -> Option<Instant> {
        macos::last_space_gesture()
    }

    fn mission_control_active(&mut self, outputs: &macos::DisplayOutputs) -> bool {
        macos::mission_control_active(&outputs.screens())
    }

    fn mission_control_at(&mut self) -> Option<Instant> {
        macos::last_mission_control()
    }

    fn raise_window(&mut self, window: &crate::PhysicalWindowId) -> bool {
        macos::raise_window(window)
    }

    fn focus_window(&mut self, window: &crate::PhysicalWindowId) -> bool {
        macos::focus_window(window)
    }

    fn window_has_multiple_tabs(&mut self, window: &crate::PhysicalWindowId) -> bool {
        macos::window_has_multiple_tabs(window)
    }

    fn detach_tab(&mut self, window: &crate::PhysicalWindowId) -> macos::TabDetachResult {
        macos::detach_tab(window)
    }

    fn launch_application(&mut self, bundle_id: &str) -> bool {
        macos::launch_application(bundle_id)
    }

    fn pointer_location(&mut self) -> Option<(i32, i32)> {
        macos::mouse_position()
    }

    fn hover_window_at(
        &mut self,
        point: (i32, i32),
        outputs: &macos::DisplayOutputs,
    ) -> Option<u32> {
        macos::hover_window_at(point, &outputs.screens())
    }

    fn mouse_down(&mut self) -> bool {
        macos::mouse_down()
    }

    fn any_mouse_button_down(&mut self) -> bool {
        macos::any_mouse_button_down()
    }

    fn warp_pointer(&mut self, point: (i32, i32)) -> bool {
        macos::warp_pointer(point)
    }

    fn apply_managed(
        &mut self,
        placements: &[crate::Placement],
        settings: &Settings,
        cancelled: &AtomicBool,
    ) -> Vec<macos::ApplyResult> {
        // The app the user is looking at gets its frames first (#797).
        let frontmost = macos::frontmost_application();
        macos::apply_managed(placements, settings, None, frontmost.as_ref(), || {
            !cancelled.load(Ordering::Acquire)
        })
    }

    fn apply_managed_during_drag(
        &mut self,
        placements: &[crate::Placement],
        settings: &Settings,
        dragged: &crate::PhysicalWindowId,
        cancelled: &AtomicBool,
    ) -> Vec<macos::ApplyResult> {
        macos::apply_managed(
            placements,
            settings,
            Some(dragged),
            Some(&dragged.app),
            || !cancelled.load(Ordering::Acquire),
        )
    }

    fn persist_parked(
        &mut self,
        parked: &HashMap<crate::PhysicalWindowId, crate::Rect>,
    ) -> Result<(), String> {
        persist_parked(parked)
    }

    fn persist_workspace_state(
        &mut self,
        state: &crate::workspace::WorkspaceState,
    ) -> Result<(), String> {
        self.write_later(workspace_state_path(), state, "workspace", false)
    }

    fn persist_window_memory(
        &mut self,
        memory: &crate::window_memory::WindowMemory,
    ) -> Result<(), String> {
        self.write_later(window_memory_path(), memory, "window memory", true)
    }

    fn persist_workspace_monitor(
        &mut self,
        workspace: WorkspaceId,
        selector: &DisplaySelector,
    ) -> Result<(), String> {
        let path = crate::config::config_path().ok_or("HOME is unavailable")?;
        crate::config::save_workspace_monitor_at(&path, workspace, selector).map(|_| ())
    }

    fn journal(&mut self, line: &crate::journal::JournalLine) {
        static FAILED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        let result = crate::journal::default_paths()
            .ok_or_else(|| "HOME is unavailable".to_owned())
            .and_then(|(path, rotated)| crate::journal::append(&path, &rotated, line));
        match result {
            Ok(()) => FAILED.store(false, Ordering::Relaxed),
            // Log the first failure of a run, not every event.
            Err(error) if !FAILED.swap(true, Ordering::Relaxed) => {
                log_event!("arrangement journal unavailable: {error}");
            }
            Err(_) => {}
        }
    }

    fn flush_state(&mut self) {
        if !self.writer.flush(STATE_FLUSH_TIMEOUT) {
            log_event!("state writes still pending after {STATE_FLUSH_TIMEOUT:?}");
        }
    }
}

const STATE_FLUSH_TIMEOUT: Duration = Duration::from_secs(5);
/// Generous upper bound on `window-memory.json` before parsing (128 apps × 32 windows).
const MAX_WINDOW_MEMORY_BYTES: u64 = 4 * 1024 * 1024;

fn window_memory_path() -> Option<PathBuf> {
    crate::config::application_support_path("window-memory.json")
}

/// Window memory is advisory: unreadable or invalid memory is logged and
/// replaced by an empty memory rather than blocking startup or recovery.
pub(super) fn load_window_memory() -> crate::window_memory::WindowMemory {
    let Some(path) = window_memory_path() else {
        return crate::window_memory::WindowMemory::default();
    };
    load_window_memory_from(&path)
}

fn load_window_memory_from(path: &std::path::Path) -> crate::window_memory::WindowMemory {
    let memory = load_bounded_owner_only_json::<crate::window_memory::WindowMemory>(
        path,
        "window memory",
        MAX_WINDOW_MEMORY_BYTES,
    )
    .and_then(|memory| {
        let memory = memory.unwrap_or_default();
        memory
            .validate()
            .map(|()| memory)
            .map_err(|error| format!("window memory is invalid: {error}"))
    });
    memory.unwrap_or_else(|error| {
        log_event!("ignoring {error}");
        crate::window_memory::WindowMemory::default()
    })
}

fn load_bounded_owner_only_json<T: serde::de::DeserializeOwned>(
    path: &std::path::Path,
    state: &str,
    max_bytes: u64,
) -> Result<Option<T>, String> {
    use std::io::Read as _;
    let file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("failed to read {state} state: {error}")),
    };
    let metadata = file
        .metadata()
        .map_err(|error| format!("failed to inspect {state} state: {error}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        if metadata.permissions().mode() & 0o777 != 0o600
            && let Err(error) = file.set_permissions(std::fs::Permissions::from_mode(0o600))
        {
            log_event!("could not tighten {state} permissions to 0600: {error}");
        }
    }
    if metadata.len() > max_bytes {
        return Err(format!(
            "{state} state exceeds maximum size of {max_bytes} bytes"
        ));
    }
    let mut bytes = Vec::with_capacity(usize::try_from(metadata.len()).unwrap_or(0));
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|error| format!("failed to read {state} state: {error}"))?;
    if bytes.len() as u64 > max_bytes {
        return Err(format!(
            "{state} state exceeds maximum size of {max_bytes} bytes"
        ));
    }
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(|error| format!("{state} state is invalid: {error}"))
}

fn parked_path() -> Option<PathBuf> {
    crate::config::application_support_path("parked-windows.json")
}

fn workspace_state_path() -> Option<PathBuf> {
    crate::config::application_support_path("workspace-state.json")
}

pub(super) fn load_parked() -> Result<HashMap<crate::PhysicalWindowId, crate::Rect>, String> {
    let path = parked_path().ok_or("HOME is unavailable")?;
    super::parking::load_parked_file(&path)
}

fn persist_parked(parked: &HashMap<crate::PhysicalWindowId, crate::Rect>) -> Result<(), String> {
    let path = parked_path().ok_or("HOME is unavailable")?;
    let started = Instant::now();
    let result = persist_json(&path, &ParkedWindowsRef(parked), "parked-window");
    let elapsed = started.elapsed();
    if elapsed >= Duration::from_millis(500) {
        log_event!("slow parked-window state write: {}ms", elapsed.as_millis());
    }
    result
}

pub(super) fn load_workspace_state() -> Result<Option<crate::workspace::WorkspaceState>, String> {
    let path = workspace_state_path().ok_or("HOME is unavailable")?;
    let state = load_json::<crate::workspace::WorkspaceState>(&path, "workspace")?;
    if let Some(state) = &state {
        state
            .validate()
            .map_err(|error| format!("workspace state is invalid: {error}"))?;
    }
    Ok(state)
}

fn load_json<T: serde::de::DeserializeOwned>(
    path: &std::path::Path,
    state: &str,
) -> Result<Option<T>, String> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("failed to read {state} state: {error}")),
    };
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(|error| format!("{state} state is invalid: {error}"))
}

pub(super) fn recover_startup_metadata(
    config: Result<Config, String>,
    workspace_state: Result<Option<crate::workspace::WorkspaceState>, String>,
) -> (Config, Option<crate::workspace::WorkspaceState>) {
    let config = config.unwrap_or_else(|error| {
        log_event!("ignoring invalid Spaceman config during recovery: {error}");
        Config::default()
    });
    let workspace_state = workspace_state.unwrap_or_else(|error| {
        log_event!("ignoring invalid Spaceman workspace state during recovery: {error}");
        None
    });
    (config, workspace_state)
}

fn persist_json(
    path: &std::path::Path,
    value: &impl serde::Serialize,
    state: &str,
) -> Result<(), String> {
    let bytes = serde_json::to_vec(value)
        .map_err(|error| format!("failed to serialize {state} state: {error}"))?;
    crate::state_file::write_atomic(path, &bytes)
        .map_err(|error| format!("failed to write {state} state: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt as _;

    #[test]
    fn load_window_memory_tightens_permissions_and_rejects_oversized_file() {
        let dir = std::env::temp_dir().join(format!(
            "spaceman-window-memory-load-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("window-memory.json");

        let mut memory = crate::window_memory::WindowMemory::default();
        assert!(memory.mark_returning("com.example.App"));
        std::fs::write(&path, serde_json::to_vec(&memory).unwrap()).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();

        let loaded = load_window_memory_from(&path);
        assert!(loaded.returns("com.example.App"));
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );

        let oversized = vec![b' '; usize::try_from(MAX_WINDOW_MEMORY_BYTES + 1).unwrap()];
        std::fs::write(&path, oversized).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();

        let rejected = load_window_memory_from(&path);
        assert!(rejected.is_empty());
        assert!(!rejected.returns("com.example.App"));
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );

        std::fs::remove_dir_all(&dir).unwrap();
    }
}
