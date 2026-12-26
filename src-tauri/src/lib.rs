mod audio;
mod config;
mod db;
mod defs;
mod media_control;

use crate::audio::create_player_instance;
use crate::config::{create_config, get_config, load_or_setup_config_path, set_config};
use crate::db::create_sqlite_instance;
use crate::defs::{
    AudioRequest, ConfigRequest, DBData, DBRequest, MediaInterfaceChanges, MediaInterfaceMetadata,
    MediaInterfaceRequest,
};
use crate::media_control::create_media_control;
use log::{debug, error};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::sync::{mpsc, mpsc::Sender, Arc};
use std::thread::{self, JoinHandle};
use tauri::{AppHandle, Emitter, Manager};

#[tauri::command]
fn audiorequest(audio_sender: tauri::State<Mutex<Sender<AudioRequest>>>, request: AudioRequest) {
    debug!("audiorequest {:?}", request.clone());
    match audio_sender.lock() {
        Ok(audio_lock) => {
            match audio_lock.send(request) {
                Ok(()) => {}
                Err(error) => {
                    error!("{}", error);
                    // TODO: send error to frontend?
                }
            }
        }
        Err(error) => {
            error!("{}", error);
            // TODO: send error to frontend?
        }
    }
}

#[tauri::command]
fn dbrequest(db_sender: tauri::State<Mutex<Sender<DBRequest>>>, request: DBRequest) {
    debug!("dbrequest {:?}", request.clone());
    match db_sender.lock() {
        Ok(db_lock) => {
            match db_lock.send(request) {
                Ok(()) => {}
                Err(error) => {
                    error!("{}", error);
                    // TODO: send error to frontend?
                }
            }
        }
        Err(error) => {
            error!("{}", error);
            // TODO: send error to frontend?
        }
    }
}

#[tauri::command]
fn configrequest(
    app: AppHandle,
    db_sender: tauri::State<Mutex<Sender<DBRequest>>>,
    request: ConfigRequest,
) {
    debug!("configrequest {:?}", request.clone());
    match load_or_setup_config_path(app.clone()) {
        Ok(config_path) => match request {
            ConfigRequest::Get => {
                match get_config(config_path) {
                    Ok(config) => {
                        debug!("got config {:?}", config);
                        match app.emit("config_state", config) {
                            Ok(()) => {}
                            Err(error) => {
                                error!("{}", error);
                                // TODO: send error to frontend?
                            }
                        };
                    }
                    Err(error) => {
                        error!("{}", error);
                        // TODO: send error to frontend?
                    }
                }
            }
            ConfigRequest::Set(config) => {
                // send DBRequest if relevant changes to (media path, allow delete from db, allow delete files, manage_folders)
                match set_config(config_path, config) {
                    Ok(new_config) => {
                        match db_sender.lock() {
                            Ok(db_lock) => {
                                match db_lock.send(DBRequest::UpdateConfig(new_config.clone())) {
                                    Ok(()) => {}
                                    Err(error) => {
                                        error!("{}", error);
                                        // TODO: send error to frontend?
                                    }
                                }
                            }
                            Err(error) => {
                                error!("{}", error);
                                // TODO: send error to frontend?
                            }
                        }
                        match app.emit("config_state", new_config) {
                            Ok(()) => {}
                            Err(error) => {
                                error!("{}", error);
                                // TODO: send error to frontend?
                            }
                        };
                    }
                    Err(error) => {
                        error!("{}", error);
                        // TODO: emit error event
                        //app.emit(event, payload);
                    }
                }
            }
        },
        Err(error) => {
            error!("{}", error);
            // TODO: emit error event
            //app.emit(event, payload);
        }
    }
}

fn spawn_shutdown_coordinator(
    app: AppHandle,
    shutdown_flag: Arc<AtomicBool>,
    shutdown_receiver: mpsc::Receiver<()>,
    workers: Vec<JoinHandle<()>>,
) {
    let _ = thread::spawn(move || {
        if shutdown_receiver.recv().is_err() {
            return;
        }

        shutdown_flag.store(true, Ordering::SeqCst);

        for worker in workers {
            if worker.join().is_err() {
                error!("Selected backend worker panicked during shutdown");
            }
        }

        if let Some(window) = app.get_webview_window("main") {
            let _ = window.destroy();
        }
    });
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let tauri_logger = if tauri::is_dev() {
        tauri_plugin_log::Builder::new()
            .level(log::LevelFilter::Debug)
            .rotation_strategy(tauri_plugin_log::RotationStrategy::KeepSome(5))
            .build()
    } else {
        tauri_plugin_log::Builder::new()
            .level(log::LevelFilter::Info)
            .rotation_strategy(tauri_plugin_log::RotationStrategy::KeepSome(5))
            .build()
    };

    // Create channels for communication between threads
    let (audio_sender, audio_receiver) = mpsc::channel::<AudioRequest>();
    let (db_sender, db_receiver) = mpsc::channel::<DBRequest>();
    let (data_sender, data_receiver) = mpsc::channel::<DBData>();
    let db_sender_audio = db_sender.clone();
    let (media_sender, media_receiver) = mpsc::channel::<MediaInterfaceRequest>();
    let (media_metadata_sender, media_metadata_receiver) =
        mpsc::channel::<MediaInterfaceMetadata>();
    let (media_track_sender, media_track_receiver) = mpsc::channel::<MediaInterfaceChanges>();
    let (shutdown_sender, shutdown_receiver) = mpsc::channel::<()>();
    let shutdown_sender_for_events = shutdown_sender.clone();
    let shutdown_flag = Arc::new(AtomicBool::new(false));

    // Create builder and add logger
    let mut builder = tauri::Builder::default();
    builder = builder.plugin(tauri_logger);

    #[cfg(not(target_os = "linux"))]
    {
        // TODO:
        // Restoring window state works on GNOME and KDE,
        // but on fractional scaling on GNOME causes issue of window getting smaller on reopen
        builder = builder.plugin(tauri_plugin_window_state::Builder::new().build());
    }

    // Allow backend threads to shutdown gracefully
    builder = builder.on_window_event(move |_window, event| {
        if let tauri::WindowEvent::CloseRequested { api, .. } = event {
            api.prevent_close();
            let _ = shutdown_sender_for_events.send(());
        }
    });

    builder
        .plugin(tauri_plugin_single_instance::init(|_app, _args, _cwd| {}))
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_os::init())
        .manage(Mutex::new(audio_sender.clone()))
        .manage(Mutex::new(db_sender))
        .setup(move |app| {
            let mut selected_workers = Vec::new();
            match load_or_setup_config_path(app.handle().clone()) {
                Ok(config_path) => {
                    match get_config(config_path.clone()) {
                        Ok(config_state) => {
                            create_sqlite_instance(
                                app.handle().clone(),
                                db_receiver,
                                data_sender,
                                media_metadata_sender.clone(),
                                config_state,
                            );
                            selected_workers.push(create_player_instance(
                                app.handle().clone(),
                                audio_receiver,
                                data_receiver,
                                db_sender_audio,
                                media_receiver,
                                media_track_sender.clone(),
                                shutdown_flag.clone(),
                            ));
                            create_media_control(
                                app.handle().clone(),
                                media_sender,
                                media_metadata_receiver,
                                media_track_receiver,
                            );
                        }
                        Err(error) => {
                            // TODO: notify user that config has been reset to default
                            // TODO: move old config to config.json.bkp
                            error!("{}", error);
                            match create_config(config_path.clone()) {
                                Ok(config_state) => {
                                    create_sqlite_instance(
                                        app.handle().clone(),
                                        db_receiver,
                                        data_sender,
                                        media_metadata_sender.clone(),
                                        config_state,
                                    );
                                    selected_workers.push(create_player_instance(
                                        app.handle().clone(),
                                        audio_receiver,
                                        data_receiver,
                                        db_sender_audio,
                                        media_receiver,
                                        media_track_sender.clone(),
                                        shutdown_flag.clone(),
                                    ));
                                    create_media_control(
                                        app.handle().clone(),
                                        media_sender,
                                        media_metadata_receiver,
                                        media_track_receiver,
                                    );
                                }
                                Err(error) => {
                                    error!("{}", error);
                                    // TODO: setup such that all the error messages are sent to frontend on any request? Probably overkill
                                }
                            }
                        }
                    }
                }
                Err(error) => {
                    error!("{}", error.to_string());
                }
            }

            spawn_shutdown_coordinator(
                app.handle().clone(),
                shutdown_flag.clone(),
                shutdown_receiver,
                selected_workers,
            );

            return Ok(());
        })
        .invoke_handler(tauri::generate_handler![
            configrequest,
            audiorequest,
            dbrequest
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}
