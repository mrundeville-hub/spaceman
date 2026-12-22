use std::{
    collections::HashMap,
    env, fs,
    io::{self, Write},
    process::ExitCode,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::Duration,
};

mod cli;

use serde::{Deserialize, Serialize};
#[cfg(target_os = "macos")]
use spaceman::live::window_scope::WindowScope;
use spaceman::{
    Engine, Model, NativeObservation, Reconciliation, ReconciliationEvidence, Settings, reconcile,
};

#[derive(Deserialize)]
struct Replay {
    #[serde(default)]
    model: Model,
    #[serde(default)]
    evidence: ReconciliationEvidence,
    settings: Settings,
    observations: Vec<NativeObservation>,
}

#[derive(Serialize)]
struct ReplayOutput {
    steps: Vec<spaceman::Reconciliation>,
}

#[cfg(target_os = "macos")]
#[derive(Serialize)]
struct SnapshotOutput {
    observation: NativeObservation,
    reconciliation: Reconciliation,
    #[serde(skip_serializing_if = "Option::is_none")]
    apply_results: Option<Vec<spaceman::macos::ApplyResult>>,
}

#[cfg(target_os = "macos")]
#[derive(Serialize)]
struct WatchOutput {
    steps: Vec<SnapshotOutput>,
}

fn main() -> ExitCode {
    let mut args = env::args();
    let executable = args.next().unwrap_or_else(|| "spaceman".into());
    let Some(command) = args.next() else {
        print_usage(&executable);
        return ExitCode::from(2);
    };
    let arguments = args.collect::<Vec<_>>();
    let rest = arguments.iter().map(String::as_str).collect::<Vec<_>>();
    if let Some(outcome) = cli::try_run(&executable, &command, &rest) {
        return outcome.into_exit_code();
    }
    #[cfg(target_os = "macos")]
    let apply = rest.last() == Some(&"--apply");

    let result = match (command.as_str(), rest.as_slice()) {
        ("replay", [path]) => run_replay(path).and_then(to_json),
        #[cfg(target_os = "macos")]
        ("snapshot", []) => run_retile(false).and_then(to_json),
        #[cfg(target_os = "macos")]
        ("displays", []) => spaceman::macos::outputs()
            .map(|outputs| outputs.displays().to_vec())
            .map_err(|error| error.to_string())
            .and_then(to_json),
        ("doctor", []) => run_doctor(None),
        ("doctor", [hours]) => hours
            .parse::<u64>()
            .ok()
            .filter(|hours| *hours > 0)
            .ok_or_else(|| format!("hours must be a positive integer, got {hours:?}"))
            .and_then(|hours| run_doctor(Some(hours))),
        ("config-check", [path]) => spaceman::config::load_path(std::path::Path::new(path))
            .map(|_| "configuration is valid".into()),
        #[cfg(target_os = "macos")]
        ("ctl", ["restore-command-tab"]) => restore_command_tab(&arguments),
        #[cfg(target_os = "macos")]
        ("ctl", _) => spaceman::control::send(&arguments),
        #[cfg(target_os = "macos")]
        ("open", [target]) => spaceman::deep_link::parse_input(target)
            .map_err(|error| error.to_string())
            .and_then(|link| spaceman::control::send(&["open".into(), link.canonical_url()])),
        #[cfg(target_os = "macos")]
        ("hud", []) => run_hud(),
        #[cfg(target_os = "macos")]
        ("retile", [] | ["--apply"]) => run_retile(apply).and_then(to_json),
        // A lone positional "--apply" sets `apply` but always fails cycle parsing first.
        #[cfg(target_os = "macos")]
        ("watch", [cycles] | [cycles, "--apply"]) => parse_cycles(cycles)
            .and_then(|cycles| run_watch(cycles, apply, None))
            .and_then(to_json),
        #[cfg(target_os = "macos")]
        ("watch-window", [window_id, cycles] | [window_id, cycles, "--apply"]) => {
            parse_window_id(window_id)
                .and_then(|window_id| parse_cycles(cycles).map(|cycles| (window_id, cycles)))
                .and_then(|(window_id, cycles)| run_watch(cycles, apply, Some(window_id)))
                .and_then(to_json)
        }
        #[cfg(target_os = "macos")]
        ("run", [] | ["--apply"]) => run_persistent(apply),
        (known, _) if KNOWN_COMMANDS.contains(&known) => {
            print_usage(&executable);
            return ExitCode::from(2);
        }
        _ => {
            drop(writeln!(io::stderr().lock(), "unknown command: {command}"));
            print_usage(&executable);
            return ExitCode::from(2);
        }
    };

    match result {
        Ok(output) => cli::write_stdout_line(&output),
        Err(error) => {
            drop(writeln!(io::stderr().lock(), "{error}"));
            ExitCode::FAILURE
        }
    }
}

const KNOWN_COMMANDS: &[&str] = &[
    "replay",
    "config-check",
    "doctor",
    #[cfg(target_os = "macos")]
    "snapshot",
    #[cfg(target_os = "macos")]
    "displays",
    #[cfg(target_os = "macos")]
    "ctl",
    #[cfg(target_os = "macos")]
    "open",
    #[cfg(target_os = "macos")]
    "hud",
    #[cfg(target_os = "macos")]
    "retile",
    #[cfg(target_os = "macos")]
    "watch",
    #[cfg(target_os = "macos")]
    "watch-window",
    #[cfg(target_os = "macos")]
    "run",
];

fn print_usage(executable: &str) {
    drop(writeln!(
        io::stderr().lock(),
        "{}",
        cli::help::root_usage(executable)
    ));
}

fn run_doctor(hours: Option<u64>) -> Result<String, String> {
    let (live, rotated) = spaceman::journal::default_paths().ok_or("HOME is unavailable")?;
    let (lines, skipped) = spaceman::journal::read(&[&rotated, &live])?;
    let now = spaceman::journal::unix_millis();
    let since = doctor_since(now, hours);
    #[cfg(target_os = "macos")]
    let report =
        spaceman::journal::summarize_with_input(&lines, since, now, skipped, &live_input());
    #[cfg(not(target_os = "macos"))]
    let report = spaceman::journal::summarize(&lines, since, now, skipped);
    if lines.is_empty() && skipped == 0 {
        // The live Input & Shortcuts state still helps before the agent ever ran.
        let rest = report
            .strip_prefix("No journal events in this period.")
            .unwrap_or_default();
        return Ok(format!(
            "No arrangement journal at {} yet. It is written by a running Spaceman agent.{rest}",
            live.display()
        ));
    }
    Ok(report)
}

/// Secure Event Input as this process reads it now, and whether the configured shortcuts
/// pause under it. Names the holding app only, never a window.
#[cfg(target_os = "macos")]
fn live_input() -> spaceman::journal::LiveInput {
    use spaceman::macos::secure_input;
    let secure_input = if secure_input::enabled() {
        match secure_input::holder() {
            Some(holder) => format!(
                "active (pid {}, {})",
                holder.pid,
                holder.name.as_deref().unwrap_or("unknown app")
            ),
            None => "active (macOS reports no holder)".to_owned(),
        }
    } else {
        "off".to_owned()
    };
    let config = spaceman::config::Config::load().ok();
    let shortcuts = config.as_ref().map(spaceman::config::Config::shortcuts);
    spaceman::journal::LiveInput {
        secure_input,
        command_tab: spaceman::macos::symbolic_hotkeys::override_status(),
        modifier_immune: shortcuts.map(|shortcuts| shortcuts.modifier.works_during_secure_input()),
        paused_bindings: shortcuts.map_or(
            0,
            spaceman::shortcuts::Shortcuts::bindings_paused_by_secure_input,
        ),
    }
}

/// `spaceman ctl restore-command-tab`: a running agent lets go of `⌘Tab` and turns it back on;
/// with no agent (or one that does not answer), this process turns it back on itself.
#[cfg(target_os = "macos")]
fn restore_command_tab(arguments: &[String]) -> Result<String, String> {
    match spaceman::control::send(arguments) {
        Ok(message) => Ok(message),
        Err(_) => spaceman::macos::symbolic_hotkeys::restore_command_tab(),
    }
}

fn doctor_since(now: u64, hours: Option<u64>) -> u64 {
    hours.map_or(0, |hours| {
        now.saturating_sub(hours.saturating_mul(3_600_000))
    })
}

#[cfg(target_os = "macos")]
fn write_hud_frame(out: &mut impl Write, debug: &serde_json::Value) -> io::Result<()> {
    write!(out, "\x1b[2J\x1b[HSpaceman HUD  (Ctrl-C to close)\n\n")?;
    for display in debug["displays"].as_array().into_iter().flatten() {
        let frame = &display["frame"];
        let layout = if display["fullscreen_layout"].as_bool() == Some(true) {
            "Fullscreen Layout"
        } else {
            display["axis"].as_str().unwrap_or("unknown")
        };
        let workspace = display["workspace"]
            .as_str()
            .map(str::to_owned)
            .unwrap_or_else(|| display["workspace"].to_string());
        writeln!(
            out,
            "{}  workspace {}  {}  @ {},{} {}x{}",
            display["name"].as_str().unwrap_or("Display"),
            workspace,
            layout,
            frame["x"].as_i64().unwrap_or_default(),
            frame["y"].as_i64().unwrap_or_default(),
            frame["width"].as_i64().unwrap_or_default(),
            frame["height"].as_i64().unwrap_or_default(),
        )?;
        for tile in debug["tiles"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|tile| tile["workspace"] == display["workspace"])
        {
            let frame = &tile["frame"];
            let window = &tile["window"];
            let focused = if window == &debug["focused"] {
                "*"
            } else {
                " "
            };
            writeln!(
                out,
                "  {focused} window {} (pid {})  {},{} {}x{}",
                window["window_id"].as_u64().unwrap_or_default(),
                window["app"]["pid"].as_i64().unwrap_or_default(),
                frame["x"].as_i64().unwrap_or_default(),
                frame["y"].as_i64().unwrap_or_default(),
                frame["width"].as_i64().unwrap_or_default(),
                frame["height"].as_i64().unwrap_or_default(),
            )?;
        }
        writeln!(out)?;
    }
    writeln!(out, "Directional targets:")?;
    for direction in ["left", "down", "up", "right"] {
        let target = &debug["targets"][direction];
        if target.is_null() {
            writeln!(out, "  {direction:>5}: none")?;
        } else {
            writeln!(
                out,
                "  {direction:>5}: window {} (pid {})",
                target["window_id"].as_u64().unwrap_or_default(),
                target["app"]["pid"].as_i64().unwrap_or_default(),
            )?;
        }
    }
    out.flush()
}

#[cfg(target_os = "macos")]
fn run_hud() -> Result<String, String> {
    loop {
        let source = spaceman::control::send(&["debug".into()])?;
        let debug: serde_json::Value =
            serde_json::from_str(&source).map_err(|error| error.to_string())?;
        let mut stdout = io::BufWriter::new(io::stdout().lock());
        if let Err(error) = write_hud_frame(&mut stdout, &debug) {
            if error.kind() == io::ErrorKind::BrokenPipe {
                return Ok(String::new());
            }
            return Err(format!("failed to render HUD: {error}"));
        }
        thread::sleep(Duration::from_millis(150));
    }
}

fn parse_window_id(value: &str) -> Result<u32, String> {
    value
        .parse::<u32>()
        .ok()
        .filter(|window_id| *window_id > 0)
        .ok_or_else(|| "window ID must be a positive integer".into())
}

fn parse_cycles(value: &str) -> Result<u64, String> {
    value
        .parse::<u64>()
        .ok()
        .filter(|cycles| *cycles > 0)
        .ok_or_else(|| "cycles must be a positive integer".into())
}

fn to_json(value: impl Serialize) -> Result<String, String> {
    serde_json::to_string_pretty(&value)
        .map_err(|error| format!("failed to encode output: {error}"))
}

/// The probes tile like the agent: with `config.toml`'s spacing, or none when it can't be read.
#[cfg(target_os = "macos")]
fn configured_spacing(output: spaceman::Rect) -> spaceman::spacing::Spacing {
    let builtin = spaceman::macos::outputs().is_ok_and(|outputs| outputs.is_builtin(output));
    spaceman::config::Config::load()
        .map(|config| config.spacing().on_display(output, builtin))
        .unwrap_or_default()
}

#[cfg(target_os = "macos")]
fn configured_layout() -> spaceman::config::LayoutMode {
    spaceman::config::Config::load()
        .map(|config| config.layout())
        .unwrap_or_default()
}

#[cfg(target_os = "macos")]
fn run_retile(should_apply: bool) -> Result<SnapshotOutput, String> {
    let (observation, settings) =
        spaceman::macos::snapshot(1).map_err(|error| error.to_string())?;
    let spacing = configured_spacing(settings.output);
    let settings = settings.spaced(spacing).with_layout(configured_layout());
    if should_apply
        && observation
            .applications
            .iter()
            .any(|app| matches!(app, spaceman::AppObservation::Unavailable { .. }))
    {
        return Err("refusing to apply an incomplete window observation".into());
    }
    let mut engine = spaceman::Engine::default();
    let ticket = engine.begin_cycle();
    let mut reconciliation = engine
        .accept(ticket, &observation, &settings)
        .map_err(|error| format!("reconciliation rejected stale cycle: {error:?}"))?;
    reconciliation.placements = engine.placements(&settings);
    let apply_results =
        should_apply.then(|| spaceman::macos::apply(&reconciliation.placements, &settings));
    Ok(SnapshotOutput {
        observation,
        reconciliation,
        apply_results,
    })
}

#[cfg(target_os = "macos")]
fn run_watch(
    cycles: u64,
    should_apply: bool,
    initial_window_id: Option<u32>,
) -> Result<WatchOutput, String> {
    let mut engine = Engine::default();
    let mut known_apps = HashMap::new();
    let mut scope: Option<WindowScope> = None;
    let mut steps = Vec::new();

    for cycle in 1..=cycles {
        engine.invalidate();
        let ticket = engine.begin_cycle();
        let (mut observation, mut settings) = match (initial_window_id, scope.as_ref()) {
            (Some(window_id), None) => {
                spaceman::macos::snapshot_for_window(ticket.cycle, window_id)
            }
            (Some(_), Some(scope)) => {
                spaceman::macos::snapshot_in_output(ticket.cycle, scope.output)
            }
            (None, _) => spaceman::macos::snapshot(ticket.cycle),
        }
        .map_err(|error| error.to_string())?;
        settings.spacing = configured_spacing(settings.output);
        settings.layout = configured_layout();
        if let Some(initial_window_id) = initial_window_id {
            let active_scope = match &mut scope {
                Some(scope) => scope,
                None => scope.insert(WindowScope::discover(
                    &observation,
                    initial_window_id,
                    settings.output,
                )?),
            };
            active_scope.filter(&mut observation);
            settings.output = active_scope.frame;
        } else {
            spaceman::live::add_absent_applications(&mut observation, &mut known_apps);
        }
        let reconciliation = engine
            .accept(ticket, &observation, &settings)
            .map_err(|error| format!("stale synchronous cycle: {error:?}"))?;
        let placements =
            spaceman::live::applicable_placements(&observation, &reconciliation, &settings);
        let apply_results = should_apply.then(|| spaceman::macos::apply(&placements, &settings));

        steps.push(SnapshotOutput {
            observation,
            reconciliation,
            apply_results,
        });

        if cycle < cycles {
            thread::sleep(Duration::from_millis(250));
        }
    }
    Ok(WatchOutput { steps })
}

#[cfg(target_os = "macos")]
fn run_persistent(should_apply: bool) -> Result<String, String> {
    let running = Arc::new(AtomicBool::new(true));
    let stop = Arc::clone(&running);
    ctrlc::set_handler(move || stop.store(false, Ordering::Release))
        .map_err(|error| format!("failed to install signal handler: {error}"))?;

    let mut engine = Engine::default();
    let mut known_apps = HashMap::new();
    let layout = configured_layout();
    let mut output = io::BufWriter::new(io::stdout().lock());
    let mut completed_cycles = 0_u64;

    while running.load(Ordering::Acquire) {
        engine.invalidate();
        let ticket = engine.begin_cycle();
        let (mut observation, mut settings) = match spaceman::macos::snapshot(ticket.cycle) {
            Ok(snapshot) => snapshot,
            Err(spaceman::macos::SnapshotError::AccessibilityPermissionRequired) => {
                return Err(format!(
                    "{} permission is required for the persistent runtime",
                    spaceman::permission_guide::list_name()
                ));
            }
            Err(error) => {
                eprintln!(
                    "{}",
                    serde_json::json!({
                        "type": "snapshot_error",
                        "cycle": ticket.cycle,
                        "error": error.to_string(),
                    })
                );
                thread::sleep(Duration::from_millis(250));
                continue;
            }
        };
        if !running.load(Ordering::Acquire) {
            engine.invalidate();
            break;
        }
        spaceman::live::add_absent_applications(&mut observation, &mut known_apps);
        settings.spacing = configured_spacing(settings.output);
        settings.layout = layout;
        let reconciliation = engine
            .accept(ticket, &observation, &settings)
            .map_err(|error| format!("stale synchronous cycle: {error:?}"))?;
        let placements =
            spaceman::live::applicable_placements(&observation, &reconciliation, &settings);
        let apply_results = (should_apply && running.load(Ordering::Acquire)).then(|| {
            spaceman::macos::apply_while(&placements, &settings, || running.load(Ordering::Acquire))
        });
        let step = SnapshotOutput {
            observation,
            reconciliation,
            apply_results,
        };
        serde_json::to_writer(
            &mut output,
            &serde_json::json!({ "type": "cycle", "step": step }),
        )
        .map_err(|error| format!("failed to encode runtime step: {error}"))?;
        output
            .write_all(b"\n")
            .and_then(|()| output.flush())
            .map_err(|error| format!("failed to write runtime step: {error}"))?;
        completed_cycles += 1;

        for _ in 0..10 {
            if !running.load(Ordering::Acquire) {
                break;
            }
            thread::sleep(Duration::from_millis(25));
        }
    }

    Ok(serde_json::json!({
        "type": "stopped",
        "cycles": completed_cycles,
        "revision": engine.revision(),
    })
    .to_string())
}

fn run_replay(path: &str) -> Result<ReplayOutput, String> {
    let input =
        fs::read_to_string(path).map_err(|error| format!("failed to read {path}: {error}"))?;
    let replay: Replay =
        serde_json::from_str(&input).map_err(|error| format!("invalid fixture {path}: {error}"))?;
    replay
        .model
        .validate()
        .map_err(|error| format!("invalid fixture model: {error}"))?;
    if replay.settings.output.width <= 0
        || replay.settings.output.height <= 0
        || replay.settings.frame_tolerance < 0
    {
        return Err("invalid fixture settings".into());
    }
    let mut model = replay.model;
    let mut evidence = replay.evidence;
    let mut steps = Vec::new();

    for observation in replay.observations {
        let result = reconcile(&model, &observation, &evidence, &replay.settings);
        evidence.record(&observation, &result);
        model = result.model.clone();
        steps.push(result);
    }

    Ok(ReplayOutput { steps })
}

#[cfg(test)]
mod tests {
    use super::doctor_since;

    #[test]
    fn doctor_since_saturates_extreme_hour_counts_instead_of_overflowing() {
        let now = 1_795_500_000_000;
        assert_eq!(doctor_since(now, None), 0);
        assert_eq!(doctor_since(now, Some(1)), now - 3_600_000);
        assert_eq!(doctor_since(now, Some(144_115_188_075_855_872)), 0);
        assert_eq!(doctor_since(now, Some(u64::MAX)), 0);
    }
}
