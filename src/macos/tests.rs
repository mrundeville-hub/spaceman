use std::thread;

use crate::{AppInstanceId, DisplaySelector, PhysicalWindowId, Rect};

use super::{
    DisplayOutput, DisplayOutputs, any_button_down,
    apply::{group_placements_by_app, position_matches},
    ax::{
        EXPOSE_DOCK_LAYER, EXPOSE_SHIELD_LAYER, StackedWindow, WindowServerWindow, hover_target,
        is_desktop_role, is_expose_overlay_surface, is_sheet_role, should_ignore_missing_window_id,
        window_server_windows, windows_reaching_point,
    },
    classify::{
        DialogHint, TitleBar, TitleButton, WindowSubrole, is_chromium_popup, is_dialog,
        is_file_panel_identifier, is_ignored, needs_zoom_button,
    },
    events::running_application_instances,
    frontmost_application, is_process_incarnation_running, process_incarnation_matches,
    process_start_time, same_launch,
};

/// Title bars measured on macOS 27.2 with `AXFullScreenButton`, `AXZoomButton`
/// and `AXCloseButton`.
fn bar(fullscreen: TitleButton, zoom: TitleButton, close: TitleButton) -> TitleBar {
    TitleBar {
        fullscreen,
        zoom,
        close,
    }
}

#[test]
fn launch_times_match_within_the_clock_tolerance() {
    // `launchDate` and the kernel start time disagree by a few milliseconds (#735).
    assert!(same_launch(1_000_000, 1_000_000));
    assert!(same_launch(1_000_008, 1_000_000));
    assert!(same_launch(1_000_000, 1_000_250));
    assert!(!same_launch(1_000_000, 1_000_251));
    assert!(!same_launch(0, 100));
    assert!(!same_launch(100, 0));
    assert!(same_launch(0, 0));
}

/// `LaunchServices` briefly reports no app as running whenever another app registers or exits
/// (#1014). This test binary has no `LaunchServices` record, so it stands in for an app asked
/// about during such a gap: only the kernel can still vouch for it.
#[test]
fn a_live_process_unknown_to_launch_services_is_still_running() {
    let pid = std::process::id() as i32;
    let started = process_start_time(pid).unwrap();
    let running = |launched_at| {
        let app = AppInstanceId { pid, launched_at };
        let matches = process_incarnation_matches(&app);
        assert_eq!(matches, is_process_incarnation_running(&app));
        matches
    };

    assert!(running(started));
    // `launchDate` is stamped when the launch is requested, before the process starts.
    assert!(running(started - 1_400));
    // A process that reused the pid started long after the recorded launch, never before it.
    assert!(!running(started - 60_000));
    assert!(!running(started + 1_000));
    assert!(!running(0));
}

#[test]
fn primary_windows_without_a_working_fullscreen_button_still_tile() {
    use TitleButton::{Absent, Disabled, Enabled};
    use WindowSubrole::Standard;
    let none = DialogHint::default();
    // FaceTime (16:10 landscape), Phone, News, Podcasts, Games, Shortcuts and
    // System Settings: no fullscreen button, an enabled zoom button.
    assert!(!is_dialog(
        false,
        Standard,
        false,
        bar(Absent, Enabled, Enabled),
        none
    ));
    // FaceTime (2:3 portrait), or any window while it shows a sheet: all
    // traffic lights disabled, but the fullscreen button is there.
    assert!(!is_dialog(
        false,
        Standard,
        false,
        bar(Disabled, Disabled, Disabled),
        none
    ));
    // An ordinary document window.
    assert!(!is_dialog(
        false,
        Standard,
        false,
        bar(Enabled, Enabled, Enabled),
        none
    ));
    // Borderless regular-app windows (Ghostty without decorations).
    assert!(!is_dialog(
        false,
        Standard,
        false,
        bar(Absent, Absent, Absent),
        none
    ));
    // A primary window that happens to expose a default Return button still tiles.
    let default_only = DialogHint {
        default_button: true,
        ..none
    };
    assert!(!is_dialog(
        false,
        Standard,
        false,
        bar(Enabled, Enabled, Enabled),
        default_only
    ));
    assert!(!is_dialog(
        false,
        Standard,
        false,
        bar(Absent, Enabled, Enabled),
        default_only
    ));
}

#[test]
fn settings_windows_modals_and_accessory_panels_still_float() {
    use TitleButton::{Absent, Disabled, Enabled};
    use WindowSubrole::Standard;
    let none = DialogHint::default();
    // TextEdit Settings and Calculator: no fullscreen button, zoom disabled.
    assert!(is_dialog(
        false,
        Standard,
        false,
        bar(Absent, Disabled, Enabled),
        none
    ));
    // A closable window with neither button.
    assert!(is_dialog(
        false,
        Standard,
        false,
        bar(Absent, Absent, Enabled),
        none
    ));
    // Modal windows always float.
    assert!(is_dialog(
        false,
        Standard,
        true,
        bar(Enabled, Enabled, Enabled),
        none
    ));
    // Accessory apps' windows tile only with an enabled fullscreen button; an
    // enabled zoom button is not enough.
    assert!(is_dialog(
        true,
        Standard,
        false,
        bar(Absent, Enabled, Enabled),
        none
    ));
    assert!(is_dialog(
        true,
        Standard,
        false,
        bar(Disabled, Disabled, Enabled),
        none
    ));
    assert!(!is_dialog(
        true,
        Standard,
        false,
        bar(Enabled, Enabled, Enabled),
        none
    ));
    // Their buttonless windows are ignored outright.
    assert!(is_ignored(
        true,
        Standard,
        false,
        bar(Absent, Absent, Absent),
        none
    ));
    assert!(!is_ignored(
        true,
        Standard,
        false,
        bar(Absent, Absent, Enabled),
        none
    ));
    assert!(!is_ignored(
        false,
        Standard,
        false,
        bar(Absent, Absent, Absent),
        none
    ));
}

#[test]
fn open_save_panels_and_button_bar_dialogs_float() {
    use TitleButton::{Absent, Enabled};
    use WindowSubrole::{Dialog, Standard};
    let none = DialogHint::default();

    assert!(is_file_panel_identifier("open-panel"));
    assert!(is_file_panel_identifier("save-panel"));
    assert!(is_file_panel_identifier("OPEN-PANEL"));
    assert!(is_file_panel_identifier("NSOpenPanel"));
    assert!(is_file_panel_identifier("NSSavePanel"));
    assert!(!is_file_panel_identifier(""));
    assert!(!is_file_panel_identifier("main-window"));

    let buttonless = bar(Absent, Absent, Absent);
    let primary = bar(Enabled, Enabled, Enabled);

    // Standalone NSOpenPanel / NSSavePanel (no traffic lights, non-modal,
    // AXStandardWindow or AXDialog): observed and floats on AXIdentifier,
    // AXCancelButton, or buttonless AXDefaultButton.
    for subrole in [Standard, Dialog] {
        for hint in [
            DialogHint {
                file_panel: true,
                ..none
            },
            DialogHint {
                cancel_button: true,
                ..none
            },
            DialogHint {
                default_button: true,
                ..none
            },
        ] {
            assert!(!is_ignored(false, subrole, false, buttonless, hint));
            assert!(is_dialog(false, subrole, false, buttonless, hint));
        }
    }
    // Even if a file panel or cancel-button dialog exposes traffic lights, it floats.
    assert!(is_dialog(
        false,
        Standard,
        false,
        primary,
        DialogHint {
            file_panel: true,
            ..none
        }
    ));
    assert!(is_dialog(
        false,
        Standard,
        false,
        primary,
        DialogHint {
            cancel_button: true,
            ..none
        }
    ));
    assert!(is_dialog(
        true,
        Standard,
        false,
        primary,
        DialogHint {
            file_panel: true,
            ..none
        }
    ));
}

#[test]
fn chromium_extension_and_web_popups_float_while_browsers_pwas_and_devtools_tile() {
    use TitleButton::{Absent, Enabled};
    use WindowSubrole::{Dialog, Floating, Standard};
    let primary = bar(Enabled, Enabled, Enabled);
    let bitwarden_popup =
        "chrome-extension://nngceckbapebfimnlniiiahkandclblb/popup/index.html?uilocation=popout";
    let onepassword_popup =
        "chrome-extension://aeblfdkhhhdcdjpifhhbdiojplfjncoa/app/app.html#/page/unlock";
    let oauth_popup = "https://accounts.google.com/o/oauth2/v2/auth";
    let devtools_doc = "devtools://devtools/bundled/devtools_app.html?remoteBase=https://chrome-devtools-frontend.appspot.com/";

    for browser in [
        "com.google.Chrome",
        "com.google.Chrome.beta",
        "com.google.Chrome.canary",
        "com.google.Chrome.app.abcdef",
        "org.chromium.Chromium",
        "com.brave.Browser",
        "com.brave.Browser.nightly",
        "com.microsoft.edgemac",
        "com.microsoft.edgemac.Dev",
        "net.imput.helium",
        "company.thebrowser.Browser",
        "company.thebrowser.dia",
        "com.operasoftware.Opera",
        "com.operasoftware.OperaGX",
    ] {
        // #485: extension pop-out windows and `window.open(..., "popup")` windows expose
        // `AXTitleUIElement` alongside enabled fullscreen/zoom buttons, and float.
        for doc in [
            Some(bitwarden_popup),
            Some(onepassword_popup),
            Some(oauth_popup),
            Some("about:blank"),
            None,
        ] {
            assert!(
                is_chromium_popup(browser, true, doc),
                "{browser} popup with doc {doc:?} should float"
            );
            let hint = DialogHint {
                browser_popup: is_chromium_popup(browser, true, doc),
                ..DialogHint::default()
            };
            assert!(is_dialog(false, Standard, false, primary, hint));
            assert!(!needs_zoom_button(
                false,
                Standard,
                false,
                bar(Absent, Absent, Enabled),
                hint
            ));
        }

        // Normal tabbed browser and PWA windows hide the native NSWindow title
        // (`AXTitleUIElement` absent) and still tile — even when the active tab visits a
        // `chrome-extension://` page!
        for doc in [
            Some("https://example.com"),
            Some("chrome://newtab/"),
            Some(bitwarden_popup),
            None,
        ] {
            assert!(
                !is_chromium_popup(browser, false, doc),
                "{browser} normal window with doc {doc:?} must tile"
            );
            let hint = DialogHint {
                browser_popup: is_chromium_popup(browser, false, doc),
                ..DialogHint::default()
            };
            assert!(!is_dialog(false, Standard, false, primary, hint));
        }

        // Undocked DevTools (`TYPE_DEVTOOLS`) exposes `AXTitleUIElement` too, but reports
        // `devtools://` in `AXDocument` and continues to tile.
        for doc in [
            devtools_doc,
            "chrome-devtools://devtools/bundled/inspector.html",
        ] {
            assert!(
                !is_chromium_popup(browser, true, Some(doc)),
                "{browser} undocked DevTools ({doc}) must tile"
            );
        }
    }

    // `needs_zoom_button` short-circuits on `Dialog | Floating` subroles and on
    // buttonless `Standard` windows without a default button, avoiding extra AX IPC.
    assert!(needs_zoom_button(
        false,
        Standard,
        false,
        bar(Absent, Absent, Enabled),
        DialogHint::default()
    ));
    assert!(!needs_zoom_button(
        false,
        Standard,
        false,
        bar(Absent, Absent, Absent),
        DialogHint::default()
    ));
    for subrole in [Dialog, Floating] {
        assert!(!needs_zoom_button(
            false,
            subrole,
            false,
            bar(Absent, Absent, Enabled),
            DialogHint::default()
        ));
    }

    // Vivaldi has an optional "Use Native Window" mode that exposes `AXTitleUIElement` on
    // normal browser windows, so only extension URLs count as popups there.
    assert!(is_chromium_popup(
        "com.vivaldi.Vivaldi",
        true,
        Some(bitwarden_popup)
    ));
    assert!(is_chromium_popup(
        "com.vivaldi.Vivaldi.snapshot",
        true,
        Some("extension://nngceckbapebfimnlniiiahkandclblb/popup.html")
    ));
    assert!(!is_chromium_popup(
        "com.vivaldi.Vivaldi",
        false,
        Some(bitwarden_popup)
    ));
    assert!(!is_chromium_popup(
        "com.vivaldi.Vivaldi",
        true,
        Some("https://vivaldi.com")
    ));
    assert!(!is_chromium_popup("com.vivaldi.Vivaldi", true, None));

    // Native apps with standard macOS title bars expose `AXTitleUIElement` on primary
    // windows and must never be mistaken for Chromium popups; non-ASCII strings never slice
    // across UTF-8 character boundaries.
    for app in [
        "com.apple.Safari",
        "org.mozilla.firefox",
        "com.apple.Terminal",
        "com.mitchellh.ghostty",
        "com.google.ChromeX",
        "com.google.Chromé",
        "",
    ] {
        assert!(!is_chromium_popup(app, true, Some(bitwarden_popup)));
        assert!(!is_chromium_popup(app, true, Some("é")));
    }
}
/// #705: Little Ardia (`AXSystemFloatingWindow`), Little Arc (`AXSystemDialog`),
/// Settings windows (`AXDialog`), and normal-level inspectors (`AXFloatingWindow`)
/// are observed as workspace-owned floats (tiling under an explicit `tile` rule),
/// while buttonless or transient chrome popups remain ignored.
#[test]
fn little_browser_popups_and_dialogs_observe_as_floats_while_chrome_popups_ignore() {
    use TitleButton::{Absent, Disabled, Enabled};
    use WindowSubrole::{Dialog, Floating, Standard};
    let none = DialogHint::default();

    assert_eq!(WindowSubrole::parse("AXStandardWindow"), Some(Standard));
    assert_eq!(WindowSubrole::parse("AXDialog"), Some(Dialog));
    assert_eq!(WindowSubrole::parse("AXSystemDialog"), Some(Dialog));
    assert_eq!(WindowSubrole::parse("AXFloatingWindow"), Some(Floating));
    assert_eq!(
        WindowSubrole::parse("AXSystemFloatingWindow"),
        Some(Floating)
    );
    // Browser extension popups, Find-in-Page, tooltips, Finder desktop, Quick Look.
    for non_window in ["AXUnknown", "AXDesktop", "Quick Look", ""] {
        assert_eq!(WindowSubrole::parse(non_window), None, "{non_window}");
    }

    // Little Ardia (`AXSystemFloatingWindow` with full traffic lights) and
    // Little Arc (`AXSystemDialog` with close/minimize): observed, float by default.
    let little_ardia = bar(Enabled, Enabled, Enabled);
    assert!(!is_ignored(false, Floating, false, little_ardia, none));
    assert!(is_dialog(false, Floating, false, little_ardia, none));

    // Little Ardia while a sheet disables its traffic lights stays observed.
    let sheet_attached = bar(Disabled, Disabled, Disabled);
    assert!(!is_ignored(false, Floating, false, sheet_attached, none));
    assert!(is_dialog(false, Floating, false, sheet_attached, none));

    let little_arc = bar(Absent, Absent, Enabled);
    assert!(!is_ignored(false, Dialog, false, little_arc, none));
    assert!(is_dialog(false, Dialog, false, little_arc, none));

    // Xcode / Ardia Settings (`AXDialog`, enabled close + zoom) and Transmission's
    // Torrent Inspector (`AXFloatingWindow`, enabled close + zoom): observed, float.
    let settings_or_inspector = bar(Absent, Enabled, Enabled);
    for subrole in [Dialog, Floating] {
        assert!(!is_ignored(
            false,
            subrole,
            false,
            settings_or_inspector,
            none
        ));
        assert!(is_dialog(
            false,
            subrole,
            false,
            settings_or_inspector,
            none
        ));
    }

    // Transient non-window overlays at layer 0 stay ignored even under a `tile` rule:
    // - Emacs `corfu`/`posframe` child frames (`AXFloatingWindow`, buttonless)
    // - macOS screen-share purple pill (`AXDialog`, buttonless)
    let buttonless = bar(Absent, Absent, Absent);
    assert!(is_ignored(false, Floating, false, buttonless, none));
    assert!(is_ignored(false, Dialog, false, buttonless, none));

    // - Xcode `Open Quickly` / `Quick Actions` (`AXDialog`, disabled close, no fullscreen)
    let open_quickly = bar(Absent, Enabled, Disabled);
    assert!(is_ignored(false, Dialog, false, open_quickly, none));
    assert!(is_ignored(false, Floating, false, open_quickly, none));

    // - Accessory menu-bar popovers with non-standard subroles stay ignored without an
    //   enabled close or fullscreen button, even if they carry default/cancel buttons.
    for subrole in [Dialog, Floating] {
        for hint in [
            none,
            DialogHint {
                cancel_button: true,
                default_button: true,
                ..none
            },
        ] {
            assert!(is_ignored(true, subrole, false, buttonless, hint));
            assert!(is_ignored(
                true,
                subrole,
                false,
                bar(Absent, Absent, Disabled),
                hint
            ));
        }
    }
}

#[test]
fn processes_without_a_launch_date_are_identified_by_their_kernel_start_time() {
    let now = crate::config::now().as_millis() as u64;
    let started = process_start_time(std::process::id() as i32).unwrap();
    assert!(started <= now && now - started < 3_600_000);
    assert_eq!(process_start_time(std::process::id() as i32), Some(started));
    assert_eq!(process_start_time(0), None);
}

#[test]
fn pointer_hit_testing_uses_front_to_back_geometry_without_ax_focus() {
    let front = WindowServerWindow {
        pid: 1,
        id: 10,
        layer: 0,
        frame: Rect {
            x: -1000,
            y: -200,
            width: 400,
            height: 300,
        },
    };
    let behind = WindowServerWindow {
        pid: 2,
        id: 20,
        layer: 0,
        frame: Rect {
            width: 800,
            ..front.frame
        },
    };
    let windows = [front, behind];
    let ids = |point| {
        windows_reaching_point(&windows, point)
            .map(|window| window.id)
            .collect::<Vec<_>>()
    };
    assert_eq!(ids((-900, -100)), [10, 20]);
    assert_eq!(ids((-500, -100)), [20]);
    assert!(ids((100, 100)).is_empty());
}

#[test]
fn pointer_hit_testing_includes_windows_whose_resize_border_reaches_a_gap() {
    let left = WindowServerWindow {
        pid: 1,
        id: 10,
        layer: 0,
        frame: Rect {
            x: 0,
            y: 0,
            width: 500,
            height: 800,
        },
    };
    // An 8-point gap: the pointer at x 504 is over neither window.
    let right = WindowServerWindow {
        pid: 2,
        id: 20,
        layer: 0,
        frame: Rect {
            x: 508,
            ..left.frame
        },
    };
    let windows = [right, left];
    let ids = |point| {
        windows_reaching_point(&windows, point)
            .map(|window| window.id)
            .collect::<Vec<_>>()
    };
    assert_eq!(ids((504, 400)), [20, 10]);
    // Just past the left window's edge, inside the right one.
    assert_eq!(ids((509, 400)), [20, 10]);
    assert_eq!(ids((300, 400)), [10]);
    assert!(ids((540, 900)).is_empty());
}

#[test]
fn pointer_hit_testing_handles_extreme_i32_coordinates_without_overflow() {
    let at_min = WindowServerWindow {
        pid: 1,
        id: 1,
        layer: 0,
        frame: Rect {
            x: i32::MIN,
            y: i32::MIN,
            width: 100,
            height: 100,
        },
    };
    let at_max = WindowServerWindow {
        pid: 2,
        id: 2,
        layer: 0,
        frame: Rect {
            x: i32::MAX - 5,
            y: i32::MAX - 5,
            width: i32::MAX,
            height: i32::MAX,
        },
    };
    let negative_size = WindowServerWindow {
        pid: 3,
        id: 3,
        layer: 0,
        frame: Rect {
            x: i32::MIN,
            y: i32::MIN,
            width: i32::MIN,
            height: i32::MIN,
        },
    };
    let windows = [at_min, at_max, negative_size];
    let ids = |point| {
        windows_reaching_point(&windows, point)
            .map(|window| window.id)
            .collect::<Vec<_>>()
    };
    assert_eq!(ids((i32::MIN, i32::MIN)), [1]);
    assert!(ids((i32::MIN + 110, i32::MIN)).is_empty());
    assert_eq!(ids((i32::MAX, i32::MAX)), [2]);
    assert_eq!(ids((i32::MAX - 15, i32::MAX - 15)), [2]);
    assert!(ids((0, 0)).is_empty());
}

#[test]
fn position_only_validation_ignores_window_size() {
    let target = Rect {
        x: 100,
        y: 200,
        width: 800,
        height: 600,
    };
    let differently_sized = Rect {
        width: 320,
        height: 240,
        ..target
    };

    assert!(position_matches(differently_sized, target));
}

#[test]
fn managed_layout_reads_each_app_window_list_once() {
    let app = AppInstanceId {
        pid: 1,
        launched_at: 1,
    };
    let windows: Vec<_> = (1..=256)
        .map(|window_id| PhysicalWindowId {
            app: app.clone(),
            window_id,
        })
        .collect();
    let placements: Vec<_> = windows
        .iter()
        .map(|window| (window, Rect::default()))
        .collect();

    let groups = group_placements_by_app(&placements);

    assert_eq!(groups.len(), 1);
    assert_eq!(groups[0].0, app);
    assert_eq!(groups[0].1.len(), 256);
}

#[test]
fn arbitrary_display_topology_resolves_preferences_and_fallbacks() {
    let outputs = DisplayOutputs::new(vec![
        DisplayOutput {
            id: "main-id".into(),
            name: "Built-in".into(),
            frame: Rect::default(),
            is_main: true,
        },
        DisplayOutput {
            id: "second-id".into(),
            name: "Studio Display".into(),
            frame: Rect {
                x: 100,
                ..Rect::default()
            },
            is_main: false,
        },
        DisplayOutput {
            id: "third-id".into(),
            name: "Projector".into(),
            frame: Rect {
                x: 200,
                ..Rect::default()
            },
            is_main: false,
        },
    ])
    .unwrap();

    assert_eq!(outputs.displays().len(), 3);
    assert_eq!(
        outputs
            .resolve(&DisplaySelector::Preferred("third-id".into()))
            .id,
        "third-id"
    );
    assert_eq!(
        outputs
            .resolve(&DisplaySelector::Preferred("missing".into()))
            .id,
        "main-id"
    );
}

fn current_phys_footprint() -> u64 {
    // SAFETY: `rusage_info_v4` is a plain C struct of integer counters valid when zero-initialized.
    let mut info = unsafe { std::mem::zeroed::<libc::rusage_info_v4>() };
    // SAFETY: `info` is writable stack storage matching `RUSAGE_INFO_V4`.
    let rc = unsafe {
        libc::proc_pid_rusage(
            libc::getpid(),
            libc::RUSAGE_INFO_V4,
            (&raw mut info).cast::<libc::rusage_info_t>(),
        )
    };
    assert_eq!(rc, 0, "proc_pid_rusage failed");
    info.ri_phys_footprint
}

#[test]
fn worker_thread_queries_drain_objective_c_autorelease_pool() {
    let (baseline, after) = thread::spawn(|| {
        for _ in 0..10 {
            let apps = running_application_instances();
            drop(frontmost_application());
            if let Some(first) = apps.first() {
                std::hint::black_box(is_process_incarnation_running(first));
            }
        }
        let baseline = current_phys_footprint();
        for _ in 0..400 {
            let apps = running_application_instances();
            drop(frontmost_application());
            for app in &apps {
                std::hint::black_box(is_process_incarnation_running(app));
            }
        }
        let after = current_phys_footprint();
        (baseline, after)
    })
    .join()
    .expect("worker thread panicked");

    let growth = after.saturating_sub(baseline);
    assert!(
        growth < 2 * 1024 * 1024,
        "worker thread leaked {growth} bytes of phys_footprint across 400 cycles (baseline={baseline}, after={after})"
    );
}

#[test]
fn window_event_monitor_wakes_parked_run_loop_on_refresh_and_drop() {
    let monitor = super::WindowEventMonitor::new();
    assert!(monitor.take_dirty(false));
    // Let the AX event thread park inside `CFRunLoop::run_in_mode` (24h timeout).
    thread::sleep(std::time::Duration::from_millis(25));
    monitor.refresh_applications();
    thread::sleep(std::time::Duration::from_millis(10));
    let stop_started = std::time::Instant::now();
    drop(monitor);
    assert!(
        stop_started.elapsed() < std::time::Duration::from_secs(2),
        "parked event monitor took {:?} to wake and stop",
        stop_started.elapsed()
    );
}

#[test]
fn missing_window_id_skips_non_standard_elements_like_finders_desktop() {
    // Finder reports the desktop as an AXScrollArea / AXDesktop entry without a CGWindowID.
    assert!(should_ignore_missing_window_id(
        Some("AXScrollArea"),
        Some("AXDesktop"),
    ));
    assert!(should_ignore_missing_window_id(Some("AXScrollArea"), None));
    assert!(should_ignore_missing_window_id(
        Some("AXWindow"),
        Some("AXDesktop"),
    ));
    // Standard windows or unreadable elements stay conservative (Unavailable).
    assert!(!should_ignore_missing_window_id(
        Some("AXWindow"),
        Some("AXStandardWindow"),
    ));
    assert!(!should_ignore_missing_window_id(Some("AXWindow"), None));
    assert!(!should_ignore_missing_window_id(None, None));
}

#[test]
fn finders_desktop_is_recognized_as_the_desktop() {
    // #991: selecting a desktop item makes this Finder's focused element.
    assert!(is_desktop_role(Some("AXScrollArea"), Some("AXDesktop")));
    assert!(!is_desktop_role(Some("AXWindow"), Some("AXStandardWindow")));
    assert!(!is_desktop_role(Some("AXScrollArea"), None));
    assert!(!is_desktop_role(None, None));
}

#[test]
fn only_sheets_resolve_to_their_parent_window() {
    // #1017: a focused sheet stands in for the window it is attached to.
    assert!(is_sheet_role(Some("AXSheet")));
    assert!(!is_sheet_role(Some("AXWindow")));
    assert!(!is_sheet_role(Some("AXScrollArea")));
    assert!(!is_sheet_role(None));
}

#[test]
fn any_held_mouse_button_counts_as_down() {
    use objc2_core_graphics::CGMouseButton;
    // #422: the right (or middle) button held blocks a pointer warp like the left.
    assert!(!any_button_down(|_| false));
    for held in [
        CGMouseButton::Left,
        CGMouseButton::Right,
        CGMouseButton::Center,
    ] {
        assert!(any_button_down(|button| button == held));
    }
}

#[test]
fn held_modifiers_combines_hid_and_session_flags() {
    use super::modifiers_from_flags;
    use objc2_core_graphics::CGEventFlags;
    let empty = CGEventFlags(0);
    let none = crate::shortcuts::Modifiers {
        command: false,
        control: false,
        option: false,
        shift: false,
    };
    assert_eq!(modifiers_from_flags(empty, empty), none);

    // Physical Option+Shift survives Option being stripped from CombinedSessionState (#930).
    let hid = CGEventFlags::MaskAlternate | CGEventFlags::MaskShift;
    let session = CGEventFlags::MaskShift;
    assert_eq!(
        modifiers_from_flags(hid, session),
        crate::shortcuts::Modifiers {
            option: true,
            shift: true,
            ..none
        }
    );

    // Software-injected Command (Screen Sharing, Universal Control) still reads as held.
    assert_eq!(
        modifiers_from_flags(empty, CGEventFlags::MaskCommand),
        crate::shortcuts::Modifiers {
            command: true,
            ..none
        }
    );
}

mod hover;

/// Asks this Mac's window server, so it needs a desktop session that holds still for a second.
#[test]
#[ignore = "performance benchmark"]
fn asking_for_a_few_windows_answers_as_the_full_list_does_and_sooner() {
    let windows: Vec<_> = window_server_windows(objc2_core_graphics::CGWindowListOption::OptionAll)
        .expect("a window list")
        .into_iter()
        .map(|window| {
            let app = AppInstanceId {
                pid: window.pid,
                launched_at: 1,
            };
            (
                PhysicalWindowId {
                    app,
                    window_id: window.id,
                },
                window.frame,
            )
        })
        .collect();
    let ids: Vec<_> = windows.iter().map(|(id, _)| id.clone()).collect();
    let frames = super::window_server_frames_of(&ids).expect("frames");
    for (id, frame) in &windows {
        assert_eq!(frames.get(&id.window_id), Some(frame), "{id:?}");
        assert_eq!(super::window_server_frame(id), Some(*frame), "{id:?}");
    }
    let mut gone = ids[0].clone();
    gone.window_id = u32::MAX;
    assert_eq!(super::window_server_frame(&gone), None);
    let time = |read: &dyn Fn()| {
        let started = std::time::Instant::now();
        (0..50).for_each(|_| read());
        started.elapsed() / 50
    };
    let few = &ids[..ids.len().min(3)];
    let targeted = time(&|| drop(super::window_server_frames_of(few)));
    let full = time(&|| drop(super::window_server_frames()));
    println!(
        "{} windows: {targeted:?} for {} of them, {full:?} for all",
        ids.len(),
        few.len()
    );
    assert!(targeted < full);
}
