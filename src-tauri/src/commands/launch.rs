use crate::state::{AppState, PendingLaunch};
use tauri::State;

/// Called by the frontend after a successful unlock. Replays an OS-provided
/// file / `--play-url` launch that arrived while the workspace was locked.
/// Returns whether a pending launch was dispatched.
#[tauri::command]
pub fn replay_pending_launch(state: State<'_, AppState>) -> Result<bool, String> {
    Ok(replay_pending_launch_impl(state.inner()))
}

/// Command logic kept out of the thin Tauri handler.
///
/// The launch is claimed before checking the lock so two concurrent replays
/// cannot dispatch the same item twice. If a lock/switch raced the unlock and
/// the workspace is still unavailable, the launch is put back for the next
/// unlock instead of being discarded. Files and streams share one slot.
pub(crate) fn replay_pending_launch_impl(state: &AppState) -> bool {
    let Some(pending) = state.take_pending_launch() else {
        return false;
    };
    if state.is_locked() {
        // Put it back for the next unlock, without clobbering a newer launch
        // that may have arrived while this check was running.
        state.restore_pending_launch(pending);
        return false;
    }
    match pending {
        PendingLaunch::Paths(paths) => crate::play_launched_files(state.clone(), paths),
        PendingLaunch::Url(url) => crate::play_stream_url(state.clone(), url),
    }
    true
}
