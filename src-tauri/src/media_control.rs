use crate::defs::{MediaInterfaceChanges, MediaInterfaceMetadata, MediaInterfaceRequest};
use base64::{engine::general_purpose, Engine as _};
use log::error;
use souvlaki::{
    MediaControlEvent, MediaControls, MediaMetadata, MediaPlayback, MediaPosition, PlatformConfig,
    SeekDirection,
};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::Arc;
use std::thread;
use std::time::Duration;
use tauri::{AppHandle, Manager};

const COVER_FILE_PREFIX: &str = "cover_";

// Delete every cached cover file so listening to many tracks does not accumulate files.
// Best effort: failures are logged and never block writing the new cover.
fn remove_cover_files(cache_dir: &Path) {
    match fs::read_dir(cache_dir) {
        Ok(entries) => {
            for entry in entries.flatten() {
                let path = entry.path();
                let is_cover_file = path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with(COVER_FILE_PREFIX));
                if is_cover_file && path.is_file() && fs::remove_file(&path).is_err() {
                    error!(
                        "media_control: failed to remove stale cover file: {}",
                        path.display()
                    );
                }
            }
        }
        Err(error) => {
            error!("media_control: failed to read cache dir for cover cleanup: {error}");
        }
    }
}

// GNOME Shell loads mpris:artUrl via Gio.File.new_for_uri(), which has no
// data: scheme handler, so covers must be published as file:// URLs.
fn cover_data_uri_to_file_url(cover: &str, track_id: i64, cache_dir: &Path) -> Option<String> {
    let (_, data) = cover.split_once(',')?;
    let bytes = general_purpose::STANDARD.decode(data).ok()?;

    let extension = if cover.contains("jpeg") || cover.contains("jpg") {
        "jpg"
    } else if cover.contains("png") {
        "png"
    } else {
        "img"
    };

    let file_name = format!("{COVER_FILE_PREFIX}{track_id}.{extension}");
    let file_path = cache_dir.join(file_name);

    // Keep exactly one cover in the cache directory: the one about to be written.
    remove_cover_files(cache_dir);

    if fs::write(&file_path, bytes).is_err() {
        return None;
    }

    return Some(format!("file://{}", file_path.display()));
}

fn playback_with_progress(playing: bool, position_ms: i64) -> MediaPlayback {
    let progress = MediaPosition(Duration::from_millis(position_ms.max(0) as u64));
    if playing {
        MediaPlayback::Playing {
            progress: Some(progress),
        }
    } else {
        MediaPlayback::Paused {
            progress: Some(progress),
        }
    }
}

pub fn create_media_control(
    app: AppHandle,
    media_sender: Sender<MediaInterfaceRequest>,
    db_data_receiver: Receiver<MediaInterfaceMetadata>,
    media_track_receiver: Receiver<MediaInterfaceChanges>,
) {
    thread::spawn(move || {
        // Windows requires a window handle to attach the media controls to.
        #[cfg(target_os = "windows")]
        let hwnd = {
            use raw_window_handle::{HasWindowHandle, RawWindowHandle};
            let Some(window) = app.get_webview_window("main") else {
                error!("media_control: failed to find main window");
                return;
            };
            let Ok(handle) = window.window_handle() else {
                error!("media_control: failed to get window handle");
                return;
            };
            match handle.as_raw() {
                RawWindowHandle::Win32(handle) => Some(handle.hwnd.get() as *mut std::ffi::c_void),
                _ => {
                    error!("media_control: unexpected window handle type");
                    return;
                }
            }
        };
        #[cfg(not(target_os = "windows"))]
        let hwnd = None;

        let config = PlatformConfig {
            dbus_name: "anmutunes",
            display_name: "anmutunes",
            hwnd,
        };
        let mut controls = match MediaControls::new(config) {
            Ok(controls) => controls,
            Err(error) => {
                error!("media_control: failed to create media controls: {error}");
                return;
            }
        };

        let media_sender_attach = media_sender.clone();
        // Shared current position (ms): the event handler needs it to resolve
        // relative seeks (MPRIS Seek) into absolute ones. The factory takes a
        // clone; the loop keeps the canonical handle for storing/loading.
        let position_shared = Arc::new(AtomicI64::new(0));
        let position_attach = position_shared.clone();
        let attach_handler = move || {
            let sender = media_sender_attach.clone();
            let position_shared = position_attach.clone();
            move |event: MediaControlEvent| {
                let request = match event {
                    MediaControlEvent::Play
                    | MediaControlEvent::Pause
                    | MediaControlEvent::Toggle => MediaInterfaceRequest::PlayPause,
                    MediaControlEvent::Next => MediaInterfaceRequest::Next,
                    MediaControlEvent::Previous => MediaInterfaceRequest::Prev,
                    // Absolute seek from the media controls (SetPosition).
                    MediaControlEvent::SetPosition(position) => {
                        MediaInterfaceRequest::Seek(position.0.as_millis() as i64)
                    }
                    // Relative seek (Seek), resolved against the current
                    // position and clamped at zero.
                    MediaControlEvent::SeekBy(direction, offset) => {
                        let offset_ms = offset.as_millis() as i64;
                        let target = match direction {
                            SeekDirection::Forward => {
                                position_shared.load(Ordering::Relaxed) + offset_ms
                            }
                            SeekDirection::Backward => {
                                position_shared.load(Ordering::Relaxed) - offset_ms
                            }
                        };
                        MediaInterfaceRequest::Seek(target.max(0))
                    }
                    _ => return,
                };
                if sender.send(request).is_err() {
                    error!("media_control: failed to send request to audio backend");
                }
            }
        };

        // The media session starts hidden on every platform and is attached
        // only while a track is loaded (detach/attach toggling):
        // - Windows: SMTC IsEnabled defaults to true; detach() sets it to
        //   false, hiding the controls from the system overview, and
        //   attach() re-enables them.
        // - Linux/MPRIS: attach() starts the D-Bus service and registers the
        //   player; detach() stops the service, removing the player from the
        //   bus, which hides GNOME's media controls.
        // - macOS: attach()/detach() register/unregister the remote command
        //   handlers.
        // detach() on a never-attached handle is a safe no-op on all backends.
        let mut session_visible = false;
        if let Err(error) = controls.detach() {
            error!("media_control: failed to hide media controls: {error}");
        }

        // Covers are published as file:// URLs because GNOME Shell cannot load
        // data: URIs. Resolve the app cache directory once for the thread.
        let cache_dir: PathBuf = match app.path().app_cache_dir() {
            Ok(dir) => dir,
            Err(error) => {
                error!("media_control: failed to resolve cache dir: {error}");
                return;
            }
        };
        if let Err(error) = fs::create_dir_all(&cache_dir) {
            error!("media_control: failed to create cache dir: {error}");
            return;
        }

        let mut session_playing = false;
        loop {
            // The audio backend emits PositionChanged on every ~50 ms poll during playback.
            // Only sleep when both channels are empty and keep serving while messages are pending.
            let track_notification = media_track_receiver.try_recv();
            let db_notification = db_data_receiver.try_recv();
            if track_notification.is_err() && db_notification.is_err() {
                thread::sleep(Duration::from_millis(100));
            }

            match track_notification {
                Ok(MediaInterfaceChanges::TrackChanged(track_id)) => {
                    if track_id == 0 {
                        // No track is playing anymore: publish the stopped state, then detach
                        if session_visible {
                            if let Err(error) = controls.set_metadata(MediaMetadata::default()) {
                                error!("media_control: failed to clear metadata: {error}");
                            }
                            if let Err(error) = controls.set_playback(MediaPlayback::Stopped) {
                                error!("media_control: failed to set playback status: {error}");
                            }
                            match controls.detach() {
                                Ok(()) => session_visible = false,
                                Err(error) => {
                                    error!("media_control: failed to hide media controls: {error}");
                                }
                            }
                        }
                    } else {
                        // A track became current: attach the session
                        if !session_visible {
                            match controls.attach(attach_handler()) {
                                Ok(()) => session_visible = true,
                                Err(error) => {
                                    error!(
                                        "media_control: failed to attach event handler: {error}"
                                    );
                                }
                            }
                        }
                        // Request metadata for the new track from the database backend.
                        if let Err(error) =
                            media_sender.send(MediaInterfaceRequest::TrackChanged(track_id))
                        {
                            error!("media_control: failed to send TrackChanged request: {error}");
                        }
                    }
                }
                Ok(MediaInterfaceChanges::PlaybackChanged(is_playing)) => {
                    session_playing = is_playing;
                    // Only publish playback state while the session is attached
                    if session_visible {
                        let playback = playback_with_progress(
                            is_playing,
                            position_shared.load(Ordering::Relaxed),
                        );
                        if let Err(error) = controls.set_playback(playback) {
                            error!("media_control: failed to set playback status: {error}");
                        }
                    }
                }
                Ok(MediaInterfaceChanges::PositionChanged(position)) => {
                    position_shared.store(position, Ordering::Relaxed);
                    // Clients that poll Position (or re-base after a seek) must see the live position,
                    // otherwise the slider snaps back to a stale value.
                    if session_visible {
                        let playback = playback_with_progress(session_playing, position);
                        if let Err(error) = controls.set_playback(playback) {
                            error!("media_control: failed to set playback status: {error}");
                        }
                    }
                }
                Err(_) => {
                    // No track, playback or position change, continue serving.
                }
            }

            match db_notification {
                Ok(media_metadata) => {
                    let cover_url = media_metadata.cover.as_deref().and_then(|cover| {
                        cover_data_uri_to_file_url(cover, media_metadata.id, &cache_dir)
                    });
                    let metadata = MediaMetadata {
                        title: Some(&media_metadata.title),
                        artist: Some(&media_metadata.artist),
                        album: Some(&media_metadata.album),
                        cover_url: cover_url.as_deref(),
                        duration: Some(Duration::from_millis(media_metadata.length.max(0) as u64)),
                    };
                    if let Err(error) = controls.set_metadata(metadata) {
                        error!("media_control: failed to set metadata: {error}");
                    }
                    session_playing = true;
                    if let Err(error) = controls.set_playback(playback_with_progress(
                        true,
                        position_shared.load(Ordering::Relaxed),
                    )) {
                        error!("media_control: failed to set playback status: {error}");
                    }
                }
                Err(_) => {
                    // No metadata update, continue serving.
                }
            }
        }
    });
}
