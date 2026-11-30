// FFI bindings expose the complete libmpv surface, and several repository
// helpers are intentionally kept for future settings/library features.
#![allow(dead_code)]

mod commands;
mod db;
mod dialog_helper;
mod error;
mod events;
mod metadata;
mod model_manager;
mod onnx_caption_engine;
mod models;
mod protected_cache;
mod mpv;
mod state;
mod upscaler_manager;
mod widget;
pub mod workspace;
#[cfg(windows)]
mod taskbar;

use db::Repository;
use models::PlaybackSession;
use onnx_caption_engine::CaptionDevice;
use state::{ActiveWorkspace, AppState};
use std::fs;
use tauri::menu::{Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::Manager;

pub(crate) fn started_from_autostart() -> bool {
    std::env::args().skip(1).any(|arg| arg == "--from-autostart")
}

const PLAY_URL_FLAG: &str = "--play-url";
/// URLs are passed verbatim to mpv; cap the length to avoid absurd argv input.
const MAX_PLAY_URL_LEN: usize = 8192;
const STREAM_SCHEMES: [&str; 4] = ["http://", "https://", "rtmp://", "rtsp://"];

fn is_supported_stream_url(value: &str) -> bool {
    STREAM_SCHEMES.iter().any(|scheme| {
        value.len() >= scheme.len()
            && value.as_bytes()[..scheme.len()].eq_ignore_ascii_case(scheme.as_bytes())
    })
}

/// `--play-url=<url>` (or `--play-url <url>`) for a direct network stream launch.
/// Only the validated string is forwarded to the player: no shell, no command
/// interpolation, no filesystem access.
fn play_url_from_args(args: impl IntoIterator<Item = String>) -> Option<String> {
    let mut args = args.into_iter().skip(1);
    while let Some(arg) = args.next() {
        let value = if let Some(rest) = arg.strip_prefix("--play-url=") {
            rest.to_string()
        } else if arg == PLAY_URL_FLAG {
            args.next()?
        } else {
            continue;
        };

        if value.is_empty() || value.len() > MAX_PLAY_URL_LEN {
            tracing::warn!("Ignoring --play-url: value is empty or too long.");
            continue;
        }
        if !is_supported_stream_url(&value) {
            tracing::warn!("Ignoring --play-url: unsupported URL scheme.");
            continue;
        }
        return Some(value);
    }
    None
}

/// Decode trivial `%XX` escapes for a URL basename without pulling in another
/// dependency. Invalid escapes or invalid UTF-8 fall back to the raw string.
fn percent_decode_trivial(value: &str) -> String {
    if !value.contains('%') {
        return value.to_string();
    }
    fn hex(byte: u8) -> Option<u8> {
        match byte {
            b'0'..=b'9' => Some(byte - b'0'),
            b'a'..=b'f' => Some(byte - b'a' + 10),
            b'A'..=b'F' => Some(byte - b'A' + 10),
            _ => None,
        }
    }
    let bytes = value.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(high), Some(low)) = (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                decoded.push(high << 4 | low);
                i += 3;
                continue;
            }
        }
        decoded.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(decoded).unwrap_or_else(|_| value.to_string())
}

/// Media files passed to the process, ignoring the executable and flags.
/// A `--play-url=<url>` argument (and the value of a split `--play-url <url>`)
/// is a stream, not a file, so it must never reach the importer.
fn media_paths_from_args(args: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut args = args.into_iter().skip(1).peekable();
    let mut paths = Vec::new();
    while let Some(arg) = args.next() {
        if arg.starts_with("--play-url=") {
            continue;
        }
        if arg == PLAY_URL_FLAG {
            // Consume the URL value so it is not mistaken for a file path.
            let _ = args.next();
            continue;
        }
        if !arg.starts_with('-') {
            paths.push(arg);
        }
    }
    paths
}

fn media_available(media: &models::MediaItem) -> bool {
    let path = &media.path;
    path.starts_with("http://")
        || path.starts_with("https://")
        || std::path::Path::new(path).is_file()
}

/// Pick the first available item, starting at the preferred index.
fn restorable_queue(
    media: Vec<models::MediaItem>,
    preferred: usize,
    name: String,
) -> Option<(Vec<models::MediaItem>, usize, String)> {
    if media.is_empty() {
        return None;
    }
    let preferred = preferred.min(media.len() - 1);
    let mut order: Vec<usize> = (preferred..media.len()).collect();
    order.extend(0..preferred);
    let index = order
        .into_iter()
        .find(|&index| media_available(&media[index]))?;
    Some((media, index, name))
}

/// Restore the last playlist as a paused queue. No play count is recorded and
/// playback does not start by itself — the user presses play when ready.
/// If there is no usable session, load the first library item instead.
fn restore_playback_session(state: &AppState) {
    if state.is_locked() {
        return;
    }
    let session = {
        let conn = state.unlocked_db().unwrap();
        match Repository::get_setting(&conn, "playback_session") {
            Ok(Some(json)) => serde_json::from_str::<PlaybackSession>(&json).ok(),
            _ => None,
        }
    };

    let restored = session.and_then(|session| {
        if session.queue.is_empty() {
            return None;
        }
        let media: Vec<models::MediaItem> = {
            let conn = state.unlocked_db().unwrap();
            session
                .queue
                .iter()
                .filter_map(|id| Repository::get_media(&conn, *id).ok().flatten())
                .collect()
        };
        restorable_queue(media, session.current_index, session.name)
    });

    let Some((media, index, name)) = restored.or_else(|| {
        let media = {
            let conn = state.unlocked_db().unwrap();
            let filter = models::MediaFilter {
                kind: None,
                favorite: None,
                search: None,
                limit: Some(200),
                offset: None,
            };
            Repository::list_media(&conn, &filter).unwrap_or_default()
        };
        restorable_queue(media, 0, "Library".to_string())
    }) else {
        return;
    };

    let item = media[index].clone();
    state.player.lock().unwrap().set_queue(media, index, name);
    let _ = state.mpv.set_paused(true);
    if state.mpv.load(&item).is_ok() {
        let _ = state.mpv.set_paused(true);
    }
    state.emit_queue();
}

fn focus_main_window(app: &tauri::AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.unminimize();
        let _ = window.show();
        let _ = window.set_focus();
    }
    crate::widget::sync_with_main_window(app);
}

/// Import OS-provided files and play the first one, off the UI thread.
/// While locked (workspace chooser / password screen) the paths are stashed
/// and replayed by `replay_pending_launch` after the user unlocks.
fn play_launched_files(state: AppState, paths: Vec<String>) {
    if state.is_locked() {
        state.stash_launch_paths(paths);
        return;
    }
    std::thread::spawn(move || {
        let playback_path = paths.first().cloned();
        if let Err(error) = commands::library::import_files_impl(&state, paths) {
            tracing::warn!("Could not import the launched file: {error}");
            return;
        }
        let Some(path) = playback_path else { return };
        let media = {
            // A lock/switch may have happened while importing; never panic on
            // a now-empty in-memory DB, and never hand stale paths to mpv.
            let conn = match state.unlocked_db() {
                Ok(conn) => conn,
                Err(error) => {
                    tracing::warn!("Launched file was locked before playback: {error}");
                    return;
                }
            };
            Repository::get_media_by_path(&conn, &path)
        };
        match media {
            Ok(Some(item)) => {
                if let Err(error) = state.play_media(&item) {
                    tracing::warn!("Could not play the launched file: {error}");
                }
            }
            Ok(None) => tracing::warn!("Launched file was not added to the library."),
            Err(error) => tracing::warn!("Could not find the launched file: {error}"),
        }
    });
}

/// Play a network stream launched with `--play-url`, off the UI thread.
/// The item is built in memory exactly like Home.vue's `playStream()`;
/// `AppState::play_media` upserts stream URLs (fingerprint `stream:<url>`),
/// so no filesystem metadata lookup is involved.
fn play_stream_url(state: AppState, url: String) {
    if state.is_locked() {
        // `play_media` refuses locked workspaces, so defer the stream just
        // like a file launch instead of dropping the URL on the lock screen.
        state.stash_launch_url(url);
        return;
    }
    std::thread::spawn(move || {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_millis() as i64)
            .unwrap_or(0);

        let basename = url
            .rsplit('/')
            .next()
            .unwrap_or("Network Stream")
            .split(['?', '#'])
            .next()
            .unwrap_or("Network Stream");
        let decoded = percent_decode_trivial(basename);
        let title = if decoded.trim().is_empty() {
            "Network Stream".to_string()
        } else {
            decoded
        };

        // Same classification as the in-app stream dialog: audio extensions
        // or radio/podcast/audio hints, otherwise video.
        let path_part = url.split(['?', '#']).next().unwrap_or(&url);
        let lower_path = path_part.to_ascii_lowercase();
        let lower_url = url.to_ascii_lowercase();
        let is_audio = [
            ".mp3", ".aac", ".m4a", ".flac", ".ogg", ".opus", ".wav", ".wma",
        ]
        .iter()
        .any(|ext| lower_path.ends_with(ext))
            || ["radio", "podcast", "audio"].iter().any(|hint| lower_url.contains(hint));

        let item = models::MediaItem {
            id: -(now % 1_000_000_000),
            path: url,
            kind: if is_audio {
                models::MediaKind::Audio
            } else {
                models::MediaKind::Video
            },
            title,
            artist: Some(if is_audio {
                "Audio Stream".to_string()
            } else {
                "Network Stream".to_string()
            }),
            album: Some("Stream".to_string()),
            duration_ms: 0,
            codec: None,
            width: None,
            height: None,
            size_bytes: 0,
            thumbnail_path: None,
            favorite: false,
            play_count: 0,
            last_played_at: Some(now),
            added_at: now,
        };

        if let Err(error) = state.play_media(&item) {
            tracing::warn!("Could not play the launched stream: {error}");
        }
    });
}

pub fn run() {
    tracing_subscriber::fmt().init();

    tauri::Builder::default()
        // Must be the first plugin: a second launch forwards its argv here and
        // exits, so "Open with" reuses the running window instead of opening a
        // duplicate application.
        .plugin(tauri_plugin_single_instance::init(|app, argv, _cwd| {
            focus_main_window(app);

            // A second launch with --play-url reuses this window and plays the
            // stream directly; it must never be imported as a local file.
            if let Some(url) = play_url_from_args(argv.clone()) {
                match app.try_state::<AppState>() {
                    Some(state) => play_stream_url(state.inner().clone(), url),
                    None => tracing::warn!(
                        "A stream was opened before the application finished starting."
                    ),
                }
                return;
            }

            let paths = media_paths_from_args(argv);
            if paths.is_empty() {
                #[cfg(windows)]
                std::thread::spawn(|| {
                    use windows_sys::Win32::UI::WindowsAndMessaging::{
                        MB_ICONINFORMATION, MB_OK, MB_SETFOREGROUND, MessageBoxW,
                    };
                    let title: Vec<u16> = "Slide Up\0".encode_utf16().collect();
                    let text: Vec<u16> = "Slide Up is already running.\0".encode_utf16().collect();
                    unsafe {
                        MessageBoxW(
                            std::ptr::null_mut(),
                            text.as_ptr(),
                            title.as_ptr(),
                            MB_OK | MB_ICONINFORMATION | MB_SETFOREGROUND,
                        );
                    }
                });
                return;
            }
            match app.try_state::<AppState>() {
                Some(state) => play_launched_files(state.inner().clone(), paths),
                None => {
                    tracing::warn!("A file was opened before the application finished starting.");
                }
            }
        }))
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_global_shortcut::Builder::new().build())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_process::init())
        .plugin(
            tauri_plugin_autostart::Builder::new()
                // Use the installer's product name so NSIS's default uninstall
                // section deletes this exact HKCU Run value.
                .app_name("Slide Up")
                .args(["--from-autostart"])
                .build(),
        )
        .setup(|app| {
            let data_dir = {
                #[cfg(debug_assertions)]
                {
                    app.path().app_data_dir()?.join("dev")
                }
                #[cfg(not(debug_assertions))]
                {
                    app.path().app_data_dir()?
                }
            };
            fs::create_dir_all(&data_dir)?;
            fs::create_dir_all(data_dir.join("thumbnails"))?;
            fs::create_dir_all(data_dir.join("screenshots"))?;

            // Global registry only; library data lives in per-workspace
            // SQLCipher databases so isolation is enforced by the file path.
            let app_db = workspace::open_app_db(&data_dir)?;
            workspace::initialize_default(&app_db, &data_dir)?;
            let active_id = workspace::last_active(&app_db)?
                .unwrap_or_else(|| workspace::DEFAULT_WORKSPACE_ID.to_string());
            let active_info = workspace::get_workspace(&app_db, &active_id)?;
            let locked = active_info.as_ref().map(|info| info.locked).unwrap_or(false);
            let password_protected = active_info
                .as_ref()
                .map(|info| info.password_protected)
                .unwrap_or(false);
            // A password-protected workspace can be unlocked without DPAPI, so
            // a failed machine-level unwrap must not prevent the app from
            // starting the unlock screen.
            let keys = match workspace::load_keys(&app_db, &active_id) {
                Ok(keys) => keys,
                Err(_) if locked && password_protected => workspace::blank_keys(&active_id),
                Err(err) => return Err(Box::new(err)),
            };
            let connection = if locked {
                // No plaintext data is reachable while a workspace is locked.
                rusqlite::Connection::open_in_memory()?
            } else {
                workspace::open_library_db(&data_dir, &active_id, &keys)?
            };

            if !locked {
                // One-time cleanup: video cover PNGs are no longer generated
                // or stored. Leave audio artwork untouched.
                let stale: Vec<(i64, String)> = {
                    let mut stmt = connection.prepare(
                        "SELECT id, thumbnail_path FROM media \
                         WHERE kind = 'video' AND thumbnail_path IS NOT NULL",
                    )?;
                    let rows = stmt.query_map([], |row| {
                        Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
                    })?;
                    rows.filter_map(Result::ok).collect()
                };
                for (id, path) in stale {
                    let cached = std::path::Path::new(&path);
                    if cached.starts_with(&data_dir) {
                        let _ = std::fs::remove_file(cached);
                        let _ = connection.execute(
                            "UPDATE media SET thumbnail_path = NULL WHERE id = ?1",
                            [id],
                        );
                    }
                }
                // Old storyboard frames were plaintext PNGs under this shared
                // folder. Encrypted frames live under workspaces/<id>/ now.
                let legacy_storyboards = data_dir.join("storyboards");
                if legacy_storyboards.exists() {
                    let _ = std::fs::remove_dir_all(&legacy_storyboards);
                }
            }

            let global_settings = app_db
                .query_row(
                    "SELECT value FROM global_settings WHERE key = 'app'",
                    [],
                    |row| row.get::<_, String>(0),
                )
                .ok();
            let local_settings = if locked {
                None
            } else {
                Repository::get_setting(&connection, "app")?
            };
            let settings = workspace::merge_settings(
                global_settings.as_deref(),
                local_settings.as_deref(),
            )?;

            let mpv = mpv::MpvClient::new(app.handle().clone(), &data_dir)?;
            // Offline caption model lifecycle. Managed so every command shares
            // one ONNX session and one download cancellation token.
            let caption_device = CaptionDevice::parse(&settings.caption_device);
            let models = model_manager::ModelManager::new(app.handle().clone(), &data_dir, caption_device)?;
            let upscalers = upscaler_manager::UpscalerManager::new(app.handle().clone(), &data_dir)?;
            let state = AppState::new(
                app.handle().clone(),
                connection,
                app_db,
                if locked {
                    None
                } else {
                    Some(ActiveWorkspace {
                        id: active_id,
                        keys,
                    })
                },
                mpv,
                settings,
                data_dir,
            );
            app.manage((*state).clone());

            app.manage(models.clone());
            app.manage(upscalers.clone());

            // Show the desktop widget as early as possible on autostart /
            // widget-only launches instead of waiting for tray/taskbar setup.
            let startup = state.settings.lock().unwrap().clone();
            if started_from_autostart() && startup.player_widget && !locked {
                widget::show_if_enabled(app.handle());
            }

            // Tray icon with a context menu. Tauri's tray manager already keeps
            // a reference alive; storing another clone in managed state would
            // survive `cleanup_before_exit()` and leave a ghost icon in the
            // Windows notification area when the process exits.
            let tray_handle = app.handle().clone();
            let toggle = MenuItem::with_id(&tray_handle, "tray_toggle", "Show / Hide", true, None::<&str>)?;
            let play_pause = MenuItem::with_id(&tray_handle, "tray_play_pause", "Play / Pause", true, None::<&str>)?;
            let next = MenuItem::with_id(&tray_handle, "tray_next", "Next", true, None::<&str>)?;
            let previous = MenuItem::with_id(&tray_handle, "tray_previous", "Previous", true, None::<&str>)?;
            let separator = PredefinedMenuItem::separator(&tray_handle)?;
            let quit = MenuItem::with_id(&tray_handle, "tray_quit", "Quit", true, None::<&str>)?;

            let tray_menu = Menu::new(&tray_handle)?;
            tray_menu.append(&toggle)?;
            tray_menu.append(&play_pause)?;
            tray_menu.append(&next)?;
            tray_menu.append(&previous)?;
            tray_menu.append(&separator)?;
            tray_menu.append(&quit)?;

            let _tray = TrayIconBuilder::new()
                .icon(app.default_window_icon().expect("application icon").clone())
                .tooltip("Slide Up")
                .menu(&tray_menu)
                .on_tray_icon_event(move |_tray, event| {
                    if let TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        ..
                    } = event
                    {
                        if let Some(window) = tray_handle.get_webview_window("main") {
                            let _ = window.show();
                            let _ = window.set_focus();
                        }
                        crate::widget::sync_with_main_window(&tray_handle);
                    }
                })
                .on_menu_event(move |app, event| {
                    if event.id() == "tray_quit" {
                        let state = app.state::<AppState>();
                        let _ = state.mpv.stop();
                        // Return the shared video HWND before the video widget
                        // is torn down, for the same shutdown reason as above.
                        widget::destroy(app);
                        for (_, window) in app.webview_windows() {
                            let _ = window.destroy();
                        }
                        // Let the event loop end after the last window is
                        // destroyed. Calling exit() here uses
                        // std::process::exit and skips Chromium's window
                        // cleanup (Chrome_WidgetWin_0 / error 1412).
                        return;
                    }
                    if event.id() == "tray_toggle" {
                        let was_visible = app
                            .get_webview_window("main")
                            .map(|window| window.is_visible().unwrap_or(false))
                            .unwrap_or(false);
                        if let Some(window) = app.get_webview_window("main") {
                            if was_visible {
                                let _ = window.hide();
                            } else {
                                let _ = window.show();
                                let _ = window.set_focus();
                            }
                        }
                        if was_visible {
                            crate::widget::show_if_enabled(app);
                        } else {
                            crate::widget::sync_with_main_window(app);
                        }
                        return;
                    }
                    let state = app.state::<AppState>();
                    let result = if event.id() == "tray_play_pause" {
                        state.mpv.toggle_pause()
                    } else if event.id() == "tray_next" {
                        state.next()
                    } else if event.id() == "tray_previous" {
                        state.previous()
                    } else {
                        Ok(())
                    };
                    if let Err(error) = result {
                        tracing::warn!("Tray playback command failed: {error}");
                    }
                })
                .build(app)?;

            // Window close handling and Windows taskbar buttons
            let close_handle = app.handle().clone();
            let close_state = state.clone();
            if let Some(window) = app.get_webview_window("main") {
                #[cfg(windows)]
                taskbar::setup_taskbar_buttons(&window);

                window.on_window_event(move |event| {
                    // Covers restoring the main window from the taskbar or by
                    // clicking it: the widget must step aside when it returns.
                    if let tauri::WindowEvent::Focused(true) = event {
                        if let Some(main_win) = close_handle.get_webview_window("main") {
                            #[cfg(windows)]
                            taskbar::ensure_buttons(&main_win);
                        }
                        crate::widget::sync_with_main_window(&close_handle);
                    }
                    if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                        let settings = close_state.settings.lock().unwrap().clone();
                        let is_playing = close_state.mpv.snapshot().status == models::PlayerStatus::Playing;

                        if settings.keep_widget_on_close && settings.player_widget {
                            // Opt-in mini-player mode: hide the main window but
                            // keep the widget and playback alive. A real quit is
                            // still available from the tray menu / taskbar Exit,
                            // both of which tear the widget down before exiting.
                            api.prevent_close();
                            if let Some(window) = close_handle.get_webview_window("main") {
                                let _ = window.hide();
                            }
                            widget::show_if_enabled(&close_handle);
                        } else if settings.taskbar_controls && is_playing {
                            api.prevent_close();
                            if let Some(window) = close_handle.get_webview_window("main") {
                                let _ = window.minimize();
                            }
                            widget::show_if_enabled(&close_handle);
                        } else if settings.minimize_to_tray {
                            api.prevent_close();
                            if let Some(window) = close_handle.get_webview_window("main") {
                                let _ = window.hide();
                            }
                            widget::show_if_enabled(&close_handle);
                        } else {
                            // This is a real quit. Stop playback and destroy the
                            // hidden widget so no WebView2 window is left open.
                            // Do not call exit(): it invokes std::process::exit
                            // while Chromium still owns windows, which causes
                            // "Failed to unregister class Chrome_WidgetWin_0.
                            // Error = 1412". With the widget gone, closing the
                            // main window leaves no windows and Tauri ends the
                            // event loop cleanly.
                            let _ = close_state.mpv.stop();
                            widget::destroy(&close_handle);
                        }
                    }
                });
            }

            // A sign-in launch shows only the desktop widget when one is
            // enabled; ordinary launches keep their configured visibility.
            // A locked workspace must reveal the unlock screen instead of the
            // widget, even on an autostart.
            let workspace_locked = state.is_locked();
            let multiple_workspaces = workspace::list_workspaces(&state.app_db.lock().unwrap())?.len() > 1;
            // A chooser needs a visible main window; never hide it behind the
            // widget while the user still has to pick a workspace.
            let widget_only = !workspace_locked
                && !multiple_workspaces
                && started_from_autostart()
                && (startup.player_widget || startup.taskbar_widget);
            let main_hidden = !workspace_locked
                && !multiple_workspaces
                && (startup.start_minimized || widget_only);
            if main_hidden {
                if let Some(window) = app.get_webview_window("main") {
                    let _ = window.hide();
                }
            } else if let Some(window) = app.get_webview_window("main") {
                // Prepare splash geometry but leave the window hidden. The
                // inline HTML reveal shows it after its first paint; showing it
                // here made the splash flash at the old position before the
                // frontend centered it (a visible "two splashes" effect).
                let _ = window.set_size(tauri::LogicalSize::new(560.0, 340.0));
                let _ = window.center();
            }

            // Restore the optional desktop widget only after the main window
            // has its final visibility. Creating its WebView2 window before
            // that made it try to focus a window that was still hidden, which
            // could stall startup and leave the UI controls unresponsive.
            // With the full window open the widget stays out of the way.
            if main_hidden {
                widget::show_if_enabled(app.handle());
            } else {
                widget::sync_with_main_window(app.handle());
            }
            if !startup.player_widget {
                widget::sync_taskbar_from_settings(app.handle());
            } else {
                widget::sync_taskbar(app.handle(), false);
            }

            if startup.auto_scan_on_startup {
                if let Some(folder) = startup.default_media_folder.clone() {
                    let scan_state = state.clone();
                    std::thread::spawn(move || {
                        let _ = commands::library::scan_folder_impl(&scan_state, &folder);
                    });
                }
            }

            restore_playback_session(&state);

            // Direct stream launch: `Slide Up.exe --play-url=<url>` plays the
            // URL without importing a file. This runs after session restore so
            // the stream is the active item, and the window is revealed for an
            // explicit stream launch even on a minimized/autostart startup.
            if let Some(url) = play_url_from_args(std::env::args()) {
                play_stream_url((*state).clone(), url);
                focus_main_window(app.handle());
            } else {
                // Files passed on the command line (file association / "Open with")
                // are imported and the first one starts playing.
                let launch_paths = media_paths_from_args(std::env::args());
                if !launch_paths.is_empty() {
                    play_launched_files((*state).clone(), launch_paths);
                }
            }

            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            commands::workspace::list_workspaces,
            commands::workspace::active_workspace,
            commands::workspace::create_workspace,
            commands::workspace::switch_workspace,
            commands::workspace::select_workspace,
            commands::workspace::lock_workspace,
            commands::workspace::unlock_workspace,
            commands::workspace::unlock_workspace_with_password,
            commands::workspace::set_workspace_password,
            commands::workspace::clear_workspace_password,
            commands::workspace::pending_workspace,
            commands::launch::replay_pending_launch,
            commands::workspace::rename_workspace,
            commands::workspace::set_workspace_avatar,
            commands::workspace::clear_workspace_avatar,
            commands::workspace::delete_workspace,
            commands::workspace::restore_workspace,
            commands::app::app_version,
            commands::app::open_external,
            commands::app::show_in_folder,
            commands::app::show_main_window,
            commands::app::show_widget_when_main_hidden,
            commands::app::is_widget_only_launch,
            commands::app::set_launch_at_startup,
            commands::app::is_launch_at_startup,
            commands::app::fetch_url_text,
            commands::associations::get_file_associations,
            commands::associations::register_file_associations,
            commands::associations::unregister_file_associations,
            commands::associations::add_custom_extension,
            commands::associations::remove_custom_extension,
            commands::associations::open_default_apps_settings,
            model_manager::check_model_status,
            model_manager::download_caption_model,
            model_manager::cancel_model_download,
            model_manager::load_caption_engine,
            model_manager::unload_caption_engine,
            model_manager::set_caption_device,
            model_manager::delete_caption_model,
            upscaler_manager::list_upscaler_models,
            upscaler_manager::download_upscaler_model,
            upscaler_manager::cancel_upscaler_download,
            upscaler_manager::delete_upscaler_model,
            dialog_helper::begin_native_dialog,
            dialog_helper::end_native_dialog,
            commands::library::pick_files,
            commands::library::pick_folder,
            commands::library::list_media,
            commands::library::get_recent,
            commands::library::clear_recent,
            commands::library::remove_from_recent,
            commands::library::get_media,
            commands::library::set_favorite,
            commands::library::delete_media,
            commands::library::clear_library,
            commands::library::scan_folder,
            commands::library::import_files,
            commands::library::get_thumbnail,
            commands::library::get_video_cover,
            commands::library::get_storyboard_frame,
            commands::library::generate_storyboard,
            commands::library::has_storyboard,
            commands::library::has_subtitle,
            commands::lyrics::get_lyrics,
            commands::lyrics::save_lyrics,
            commands::lyrics::search_lyrics,
            commands::playback::get_snapshot,
            commands::playback::list_audio_devices,
            commands::playback::play_media,
            commands::playback::play_queue,
            commands::playback::play_by_path,
            commands::playback::next,
            commands::playback::previous,
            commands::playback::toggle_pause,
            commands::playback::set_paused,
            commands::playback::stop,
            commands::playback::seek,
            commands::playback::seek_relative,
            commands::playback::set_volume,
            commands::playback::set_muted,
            commands::playback::set_speed,
            commands::playback::set_shuffle,
            commands::playback::set_repeat,
            commands::playback::set_fullscreen,
            commands::playback::toggle_pip,
            commands::playback::is_pip,
            commands::playback::get_tracks,
            commands::playback::set_video_track,
            commands::playback::set_audio_track,
            commands::playback::set_subtitle_track,
            commands::playback::add_subtitle,
            commands::playback::set_subtitle_delay,
            commands::playback::frame_step,
            commands::playback::set_aspect_ratio,
            commands::playback::set_ai_enhance,
            commands::playback::set_video_filter,
            commands::playback::auto_video_filters,
            commands::upscale::upscale_video_with_realesrgan,
            commands::playback::screenshot,
            commands::playback::sync_video_rect,
            commands::playback::set_widget_video,
            commands::playback::set_widget_video_blur,
            commands::playback::sync_widget_video_rect,
            commands::playback::set_surface_visible,
            commands::playback::set_video_layer,
            commands::playback::get_queue,
            commands::playback::queue_next,
            commands::playback::queue_add,
            commands::playback::queue_remove,
            commands::playback::queue_reorder,
            commands::playback::queue_clear,
            commands::playback::queue_play_at,
            commands::playlists::list_playlists,
            commands::playlists::create_playlist,
            commands::playlists::rename_playlist,
            commands::playlists::delete_playlist,
            commands::playlists::get_playlist_tracks,
            commands::playlists::add_to_playlist,
            commands::playlists::remove_from_playlist,
            commands::playlists::reorder_playlist,
            commands::playlists::play_playlist,
            commands::playlists::export_playlist,
            commands::playlists::import_playlist,
            commands::playlists::set_playlist_locked,
            commands::playlists::reveal_private_playlists,
            commands::playlists::hide_private_playlists,
            commands::settings::get_settings,
            commands::settings::update_settings,
            commands::settings::reset_settings,
        ])
        .run(tauri::generate_context!())
        .expect("error while running SlideUp");
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Build an argv vector with a fake executable name at index 0.
    fn args(values: &[&str]) -> Vec<String> {
        std::iter::once("Slide Up.exe")
            .chain(values.iter().copied())
            .map(str::to_string)
            .collect()
    }

    #[test]
    fn play_url_accepts_supported_schemes() {
        for url in [
            "http://example.test/audio.mp3",
            "https://example.test/live/stream.m3u8",
            "rtmp://example.test/live",
            "rtsp://example.test/camera",
            "HTTPS://example.test/uppercase",
        ] {
            let arg = format!("--play-url={url}");
            assert_eq!(
                play_url_from_args(args(&[&arg])),
                Some(url.to_string()),
                "scheme should be accepted: {url}"
            );
        }
    }

    #[test]
    fn play_url_accepts_split_form() {
        assert_eq!(
            play_url_from_args(args(&[
                "--play-url",
                "https://example.test/stream.mp4"
            ])),
            Some("https://example.test/stream.mp4".to_string())
        );
    }

    #[test]
    fn play_url_rejects_invalid_values() {
        assert_eq!(play_url_from_args(args(&[])), None);
        assert_eq!(play_url_from_args(args(&["--other-flag"])), None);
        assert_eq!(play_url_from_args(args(&["--play-url"])), None);
        assert_eq!(play_url_from_args(args(&["--play-url="])), None);

        for bad in [
            "ftp://example.test/file.mp4",
            "file:///C:/Media/song.mp3",
            "javascript:alert(1)",
            "example.test/stream.mp4",
            "  https://example.test/spaced.mp4",
        ] {
            let arg = format!("--play-url={bad}");
            assert_eq!(
                play_url_from_args(args(&[&arg])),
                None,
                "invalid URL should be rejected: {bad}"
            );
        }
    }

    #[test]
    fn play_url_rejects_oversized_values() {
        let long = format!("https://example.test/{}", "a".repeat(MAX_PLAY_URL_LEN));
        assert!(long.len() > MAX_PLAY_URL_LEN);
        let arg = format!("--play-url={long}");
        assert_eq!(play_url_from_args(args(&[&arg])), None);
    }

    #[test]
    fn play_url_ignores_bad_value_and_finds_later_valid_one() {
        let bad = "--play-url=ftp://example.test/file.mp3".to_string();
        let good = "--play-url=https://example.test/live".to_string();
        assert_eq!(
            play_url_from_args(args(&[&bad, &good])),
            Some("https://example.test/live".to_string())
        );
    }

    #[test]
    fn positional_file_args_are_unaffected() {
        let url = "https://example.test/live";
        let arg = format!("--play-url={url}");
        let argv = args(&[
            "C:\\Media\\song.mp3",
            &arg,
            "--from-autostart",
            "D:\\Media\\movie.mkv",
        ]);
        assert_eq!(play_url_from_args(argv.clone()), Some(url.to_string()));
        assert_eq!(
            media_paths_from_args(argv),
            vec![
                "C:\\Media\\song.mp3".to_string(),
                "D:\\Media\\movie.mkv".to_string()
            ]
        );
    }

    #[test]
    fn split_play_url_value_is_not_imported_as_a_file() {
        let argv = args(&[
            "--play-url",
            "https://example.test/live",
            "C:\\Media\\song.mp3",
        ]);
        assert_eq!(
            media_paths_from_args(argv),
            vec!["C:\\Media\\song.mp3".to_string()]
        );
    }

    #[test]
    fn percent_decode_handles_valid_escapes_and_keeps_bad_ones() {
        assert_eq!(percent_decode_trivial("My%20Stream.mp3"), "My Stream.mp3");
        assert_eq!(percent_decode_trivial("plain.mp4"), "plain.mp4");
        assert_eq!(percent_decode_trivial("bad%ZZ.mp4"), "bad%ZZ.mp4");
        assert_eq!(percent_decode_trivial("%FF.mp4"), "%FF.mp4");
    }
}
