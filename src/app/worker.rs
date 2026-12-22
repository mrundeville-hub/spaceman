use super::*;

#[allow(clippy::too_many_arguments)]
pub(super) fn spawn_worker(
    commands: Receiver<WorkerCommand>,
    results: Sender<WorkerResult>,
    cancelled: Arc<AtomicBool>,
    scope: ManagementScope,
    parked: HashMap<crate::PhysicalWindowId, crate::Rect>,
    config: Config,
    workspace_state: Option<crate::workspace::WorkspaceState>,
    initial_outputs: Option<macos::DisplayOutputs>,
    bridge: UiBridge,
) {
    thread::spawn(move || {
        let mut config_stamp = crate::config::modified();
        let restore_on_start = workspace_state.is_none();
        let mut runtime = objc2::rc::autoreleasepool(|_| {
            let mut runtime = Box::new(WorkspaceRuntime::new(
                scope,
                parked,
                config,
                workspace_state,
            ));
            runtime.restore_window_memory(load_window_memory());
            runtime.journal_start(!restore_on_start);
            if let Some(outputs) = initial_outputs {
                runtime.note_outputs(&outputs);
            }
            // Windows still parked afterwards are retried by the paused loop's
            // restore or, while tiling, by each cycle's unowned-window recovery.
            if restore_on_start {
                let requested = runtime.parked.len();
                let failed = runtime.restore_all();
                if requested > 0 {
                    runtime.journal_restore("startup without saved workspaces", requested, failed);
                }
            }
            runtime
        });
        while let Ok(command) = commands.recv() {
            // Every command starts uncancelled: a cancellation aimed at previous
            // work must never abort a freshly dispatched command. Background
            // cycles and previews remain interruptible; explicit user
            // commands are atomic once native writes begin.
            cancelled.store(false, Ordering::Release);
            strip::INPUT_WAITING.store(false, Ordering::Release);
            let stamp = crate::config::modified();
            if stamp != config_stamp {
                config_stamp = stamp;
                match Config::load() {
                    Ok(config) => {
                        runtime.replace_config(config);
                        log_event!("reloaded config");
                    }
                    Err(error) => log_event!("kept the previous config: {error}"),
                }
            }
            let label = command.label();
            let started = Instant::now();
            let Some(result) = objc2::rc::autoreleasepool(|_| runtime.execute(command, &cancelled))
            else {
                return;
            };
            if let Some(kept) = runtime.take_undo_kept()
                && let Some(message) = arrange::undo_partial_restore_message(kept)
            {
                bridge.publish_toast(UiHudToast::paused(message));
                bridge.publish_undo_kept(kept);
            }
            let elapsed = started.elapsed();
            if elapsed >= SLOW_WORKER_COMMAND {
                log_event!(
                    "slow worker command: {label} took {}ms",
                    elapsed.as_millis()
                );
            }
            if results.send(result).is_err() {
                return;
            }
        }
    });
}
