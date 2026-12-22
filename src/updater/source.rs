//! Updates for a build from source: "Check for Updates" runs `scripts/update` from the clone it
//! keeps at `~/.local/share/spaceman/updater`, and nothing checks unless asked. `--check` only
//! says whether `dev` moved; the run after it builds and installs. Its installer restarts this
//! app, so the script gets a process group of its own, since launchd ends the app's group with
//! the app, and writes to a file, since a pipe would break with it.

use std::fs::File;
use std::os::unix::process::CommandExt;
use std::process::{Command, ExitStatus, Stdio};

use super::*;

/// What `scripts/update --check` exits with when there is something to install.
const UPDATE_AVAILABLE: i32 = 10;

/// The updater for a copy `scripts/update` installed; `None` leaves updates off.
pub(super) fn start() -> Option<Updater> {
    if std::env::var_os("SPACEMAN_DISABLE_UPDATES").is_some_and(|value| value == "1")
        || bundle::installed_bundle()? != Path::new("/Applications/Spaceman.app")
    {
        return None;
    }
    let state = PathBuf::from(std::env::var_os("HOME")?).join(".local/share/spaceman");
    let script = state.join("updater/scripts/update");
    if !script.is_file() {
        return None;
    }
    let updater = Updater::with_phase(Phase::Idle);
    let shared = Arc::clone(&updater.shared);
    std::thread::Builder::new()
        .name("updater".into())
        .spawn(move || {
            while wait_until_asked(&shared) {
                update(&shared, &script, &state.join("updater.log"));
            }
        })
        .ok()?;
    Some(updater)
}

/// What the HUD says about a check the user asked for.
pub(super) fn toast(status: &UiUpdateStatus) -> Option<UiHudToast> {
    match status {
        UiUpdateStatus::UpToDate => Some(UiHudToast::resumed("Spaceman is up to date")),
        UiUpdateStatus::Downloading => Some(UiHudToast::resumed(
            "Updating Spaceman — it restarts when ready",
        )),
        UiUpdateStatus::Failed => Some(UiHudToast::paused("Update failed — see updater.log")),
        _ => None,
    }
}

/// False when the updater should stop.
fn wait_until_asked(shared: &Shared) -> bool {
    let mut core = shared
        .signal
        .wait_while(shared.lock(), |core| !core.check_requested && !core.stop)
        .unwrap_or_else(|error| error.into_inner());
    core.check_requested = false;
    !core.stop
}

fn update(shared: &Shared, script: &Path, log_file: &Path) {
    let phase = match run(script, &["--check"], log_file) {
        Ok(status) if status.success() => Ok(Phase::UpToDate),
        Ok(status) if status.code() == Some(UPDATE_AVAILABLE) => {
            shared.set_phase(Phase::Downloading);
            // A finished install has already restarted the app, unless it was the same build.
            run(script, &[], log_file).and_then(|status| {
                if status.success() {
                    Ok(Phase::UpToDate)
                } else {
                    Err(format!("scripts/update: {status}"))
                }
            })
        }
        Ok(status) => Err(format!("scripts/update --check: {status}")),
        Err(error) => Err(error),
    };
    // Clicks during the update asked for this one.
    shared.lock().check_requested = false;
    shared.set_phase(phase.unwrap_or_else(|error| {
        log(&error);
        Phase::Failed
    }));
}

fn run(script: &Path, arguments: &[&str], log_file: &Path) -> Result<ExitStatus, String> {
    let output = File::options().append(true).create(true).open(log_file);
    let output = output.map_err(|error| error.to_string())?;
    let errors = output.try_clone().map_err(|error| error.to_string())?;
    Command::new(script)
        .args(arguments)
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(output)
        .stderr(errors)
        .status()
        .map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    /// Runs one update with a stand-in script; returns the status it ends on and the script's log.
    fn update_with(name: &str, script: &str) -> (UiUpdateStatus, String) {
        let directory = super::super::tests::temporary(name);
        let path = directory.join("update");
        std::fs::write(&path, format!("#!/bin/sh\necho \"run $*\"\n{script}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        let updater = Updater::with_phase(Phase::Idle);
        updater.check_now();
        assert!(wait_until_asked(&updater.shared));
        let log_file = directory.join("updater.log");
        update(&updater.shared, &path, &log_file);
        let runs = std::fs::read_to_string(log_file).unwrap();
        std::fs::remove_dir_all(directory).unwrap();
        (updater.status(), runs)
    }

    #[test]
    fn a_click_installs_only_when_the_branch_moved_and_says_when_it_failed() {
        assert_eq!(
            update_with("source-current", "exit 0"),
            (UiUpdateStatus::UpToDate, "run --check\n".into())
        );
        assert_eq!(
            update_with("source-moved", "[ \"$1\" != --check ] || exit 10"),
            (UiUpdateStatus::UpToDate, "run --check\nrun \n".into())
        );
        assert_eq!(
            update_with("source-broken", "[ \"$1\" != --check ] || exit 10; exit 1"),
            (UiUpdateStatus::Failed, "run --check\nrun \n".into())
        );
        assert_eq!(
            update_with("source-offline", "exit 128"),
            (UiUpdateStatus::Failed, "run --check\n".into())
        );
    }
}
