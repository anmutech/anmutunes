use crate::defs::{
    AudioBackendState, AudioRequest, AudioState, AudioTrack, DBData, DBRequest,
    MediaInterfaceChanges, MediaInterfaceRequest, RepeatMode, StateHint,
};
use log::{debug, error};
use rand::seq::SliceRandom;
use std::fs::File;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::thread;
use tauri::{AppHandle, Emitter, Manager};

use libmpv2::events::Event;
use libmpv2::Mpv;

fn format_time(milis: i64) -> String {
    let secs = milis / 1000; // convert miliseconds to seconds
    let min = secs / 60; // get the minutes value
    let sec = secs % 60; // get the remaining seconds

    return format!("{}:{:02}", min, sec);
}

pub fn get_audio_backend_state(
    audio_backend_state_path: &PathBuf,
) -> Result<AudioBackendState, String> {
    match File::open(&audio_backend_state_path) {
        Ok(mut audio_backend_state_file) => {
            let mut audio_backend_state_json = "".to_string();

            match audio_backend_state_file.read_to_string(&mut audio_backend_state_json) {
                Ok(_) => match serde_json::from_str::<AudioBackendState>(&audio_backend_state_json)
                {
                    Ok(audio_backend_state) => {
                        return Ok(audio_backend_state);
                    }
                    Err(error) => {
                        error!("{}", error);
                        return Err(format!(
                            "{:?} is not a valid audio_backend_state.json for anmutunes",
                            audio_backend_state_path
                        ));
                    }
                },
                Err(error) => {
                    error!("{}", error);
                    return Err(format!(
                        "Could not read file: {:?}",
                        audio_backend_state_path
                    ));
                }
            }
        }
        Err(error) => {
            error!("{}", error);
            return Err(format!(
                "Could not open file: {:?}",
                audio_backend_state_path
            ));
        }
    }
}

pub fn set_audio_backend_state(
    audio_backend_state_name: &str,
    audio_backend_state_path: &PathBuf,
    audio_backend_state: AudioBackendState,
) {
    if audio_backend_state_path.ends_with(audio_backend_state_name) {
        match serde_json::to_string(&audio_backend_state) {
            Ok(audio_backend_state_json) => match File::options()
                .write(true)
                .truncate(true)
                .open(&audio_backend_state_path)
            {
                Ok(mut audio_backend_state_file) => {
                    match audio_backend_state_file.write_all(audio_backend_state_json.as_bytes()) {
                        Ok(()) => {}
                        Err(error) => {
                            error!("{}", error);
                        }
                    }
                }
                Err(error) => {
                    error!("{}", error);
                    match File::create(&audio_backend_state_path) {
                        Ok(mut audio_backend_state_file) => {
                            match audio_backend_state_file
                                .write_all(audio_backend_state_json.as_bytes())
                            {
                                Ok(()) => {}
                                Err(error) => {
                                    error!("{}", error);
                                }
                            }
                        }
                        Err(error) => {
                            error!("{}", error);
                        }
                    }
                }
            },
            Err(error) => {
                error!("{}", error);
            }
        }
    }
}

fn mpv_get_playlist_pos(mpv: &Mpv) -> Option<i64> {
    // pos = -1 if no current position (aka idle)
    match mpv.get_property::<i64>("playlist-current-pos") {
        Ok(pos) => Some(pos),
        _ => None,
    }
}

fn mpv_set_playlist_pos(mpv: &Mpv, pos: i64) -> Result<(), ()> {
    match mpv.set_property("playlist-current-pos", pos) {
        Ok(()) => return Ok(()),
        Err(e) => {
            error!("mpv: set playlist-current-pos failed: {e}");
            return Err(());
        }
    }
}

fn mpv_playlist_count(mpv: &Mpv) -> Option<i64> {
    match mpv.get_property::<i64>("playlist-count") {
        Ok(count) => Some(count),
        _ => None,
    }
}

fn mpv_playback_time(mpv: &Mpv) -> Option<i64> {
    match mpv.get_property::<f64>("playback-time/full") {
        Ok(p) => Some((p * 1000.0) as i64),
        _ => None,
    }
}

fn mpv_remove_playlist_section(mpv: &Mpv, start: usize, end: usize) {
    if start <= end {
        for pos in (start..end).rev() {
            if let Err(e) = mpv.command("playlist-remove", &[&pos.to_string()]) {
                error!("mpv: remove queue position {pos} failed: {e}");
            }
        }
    }
}

fn mpv_empty_queue(mpv: &Mpv, queue_len: usize) {
    if let Some(count) = mpv_playlist_count(mpv) {
        if queue_len <= count as usize {
            mpv_remove_playlist_section(mpv, count as usize - queue_len, count as usize);
        }
    }
}

fn mpv_empty_history(mpv: &Mpv, history_len: usize) {
    if let Some(count) = mpv_playlist_count(mpv) {
        if history_len <= count as usize {
            mpv_remove_playlist_section(mpv, 0, history_len);
        }
    }
}

fn mpv_set_index(mpv: &Mpv, index: i64) -> Result<(), ()> {
    if let Err(e) = mpv.command("playlist-play-index", &[&index.to_string()]) {
        error!("mpv: start at position failed: {e}");
        return Err(());
    }
    Ok(())
}

fn mpv_recover_oldposition(mpv: &Mpv, position: f64) {
    let seek_deadline = std::time::Instant::now() + std::time::Duration::from_millis(200);
    loop {
        match mpv.set_property("time-pos", position / 1000.0) {
            Ok(()) => break,
            Err(_) if std::time::Instant::now() < seek_deadline => {
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            Err(e) => {
                error!("mpv: seek to position failed: {e}");
                break;
            }
        }
    }
}

fn mpv_seek_position(mpv: &Mpv, position: f64) -> Result<(), ()> {
    if let Err(e) = mpv.set_property("playback-time", position / 1000.0) {
        error!("mpv: seek to {position}ms failed: {e}");
        return Err(());
    }
    Ok(())
}

fn mpv_should_play(mpv: &Mpv, should_play: bool) -> bool {
    if let Err(e) = mpv.set_property("pause", !should_play) {
        error!("mpv: play failed: {e}");
        !should_play
    } else {
        should_play
    }
}

fn mpv_is_playing(mpv: &Mpv) -> bool {
    if let Some(pos) = mpv_get_playlist_pos(mpv) {
        if pos != -1 {
            return match mpv.get_property::<bool>("pause") {
                Ok(is_paused) => !is_paused,
                Err(e) => {
                    error!("mpv: get pause failed: {e}");
                    false
                }
            };
        }
    }

    false
}

fn mpv_is_muted(mpv: &Mpv) -> bool {
    return match mpv.get_property::<bool>("mute") {
        Ok(is_muted) => is_muted,
        Err(e) => {
            error!("mpv: get mute failed: {e}");
            false
        }
    };
}

fn mpv_should_mute(mpv: &Mpv, should_mute: bool) -> bool {
    if let Err(e) = mpv.set_property("mute", should_mute) {
        error!("mpv: should_mute ({should_mute}) failed: {e}");
        !should_mute
    } else {
        should_mute
    }
}

fn mpv_stop(mpv: &Mpv) {
    if let Err(e) = mpv.command("stop", &["keep-playlist"]) {
        error!("mpv: stop failed: {e}");
    }
    mpv_should_play(mpv, false);
}

// TODO: return Ok/Err
fn mpv_append_file(mpv: &Mpv, track: &AudioTrack) {
    if let Err(e) = mpv.command("loadfile", &[&track.location, "append"]) {
        error!("mpv: add {} failed: {e}", track.location);
    }
}

// TODO: return Vec<Result> to allow parsing which were appended successfully
fn mpv_append_files(mpv: &Mpv, audiotracks: &Vec<AudioTrack>) {
    for track in audiotracks {
        mpv_append_file(mpv, &track);
    }
}

fn _mpv_print_playlist(mpv: &Mpv) {
    match mpv_playlist_count(mpv) {
        Some(count) => {
            debug!("Count: {count}");
            if count > 0 {
                for i in 0..count {
                    if let Ok(filename) =
                        mpv.get_property::<String>(&format!("playlist/{i}/filename"))
                    {
                        debug!("Entry ({i}): {filename}")
                    }
                }
            }
        }
        _ => {
            debug!("No playlist-count...")
        }
    }
}

fn _mpv_idle_now(mpv: &Mpv) -> bool {
    matches!(mpv.get_property::<bool>("idle-active"), Ok(true))
}

fn mpv_set_repeat_mode(mpv: &Mpv, repeat: &RepeatMode) {
    match repeat {
        RepeatMode::RepeatTrack => {
            let _ = mpv.set_property("loop-file", "inf");
        }
        _ => {
            let _ = mpv.set_property("loop-file", 0);
        }
    }
}

fn ids_from_audiotracks(audiotracks: &Vec<AudioTrack>) -> Vec<i64> {
    audiotracks.iter().map(|track| track.id).collect()
}

fn create_shuffled_queue(
    shuffled_queue: &mut Vec<AudioTrack>,
    queue: &Vec<AudioTrack>,
    shuffle: bool,
) {
    shuffled_queue.clear();
    shuffled_queue.extend_from_slice(queue);

    if shuffle {
        shuffled_queue.shuffle(&mut rand::rng());
    }
}

fn remove_track_by_id(audiotracks: &mut Vec<AudioTrack>, id: i64) {
    if let Some(index) = audiotracks.iter().position(|track| track.id == id) {
        audiotracks.remove(index);
    }
}

fn empty_track() -> AudioTrack {
    AudioTrack {
        id: 0,
        location: "".to_string(),
    }
}

fn mpv_set_index_or(mpv: &Mpv, index: usize, next: bool) -> StateHint {
    // resume at current when mpv is idle, else play next
    match mpv_get_playlist_pos(mpv) {
        Some(pos) if pos == -1 => {
            let _ = mpv_set_index(mpv, index as i64);
            if next {
                StateHint::Next
            } else {
                StateHint::Prev
            }
        }
        Some(_) => {
            if next {
                // https://mpv.io/manual/master/#playlist-manipulation
                // /force to terminate playback if there are no more files on the playlist.
                if let Err(e) = mpv.command("playlist-next", &["force"]) {
                    error!("mpv: next failed: {e}");
                    return StateHint::None;
                }

                StateHint::Next
            } else {
                // https://mpv.io/manual/master/#playlist-manipulation
                // /force to terminate playback if there are no more files on the playlist.
                if let Err(e) = mpv.command("playlist-prev", &["force"]) {
                    error!("mpv: prev failed: {e}");
                    return StateHint::None;
                }

                StateHint::Prev
            }
        }
        None => {
            debug!("mpv_set_index_or: mpv_get_playlist_pos returned None.");
            StateHint::None
        }
    }
}

fn mpv_repeat_queue_fix(
    mpv: &Mpv,
    repeat: &RepeatMode,
    queue: &Vec<AudioTrack>,
    current: &AudioTrack,
) {
    if *repeat == RepeatMode::RepeatQueue && current.id != 0 {
        if queue.is_empty() {
            mpv_set_repeat_mode(mpv, &RepeatMode::RepeatTrack);
        } else {
            mpv_set_repeat_mode(mpv, &RepeatMode::RepeatQueue);
        }
    }
}

pub fn create_player_instance(
    app: AppHandle,
    audio_receiver: Receiver<AudioRequest>,
    db_data_receiver: Receiver<DBData>,
    db_sender_audio: Sender<DBRequest>,
    media_receiver: Receiver<MediaInterfaceRequest>,
    media_track_sender: Sender<MediaInterfaceChanges>,
    shutdown_flag: Arc<AtomicBool>,
) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        loop {
            // MPV thread

            #[cfg(target_os = "linux")]
            {
                // otherwise mpv fails to init
                // TODO: test if LC_NUMERIC is set to C?
                unsafe {
                    libc::setlocale(libc::LC_NUMERIC, &("C".as_bytes()[0] as i8));
                }
            }

            // Vector of AudioTracks (ids and paths/URLs to your media files)
            let mut queue: Vec<AudioTrack> = vec![];
            let mut shuffled_queue: Vec<AudioTrack> = vec![];
            let mut history: Vec<AudioTrack> = vec![];
            let mut current: AudioTrack = empty_track();

            let mut shuffle: bool = false;
            let mut repeat: RepeatMode = RepeatMode::RepeatNone;

            let mut volume: i32 = 100;

            let mut state_hint: StateHint = StateHint::None;

            let audio_backend_state_name = if tauri::is_dev() {
                "debug.audio_backend_state.json"
            } else {
                "audio_backend_state.json"
            };

            let audio_backend_state_path = match app.path().app_local_data_dir() {
                Ok(mut data_path) => {
                    data_path.push(audio_backend_state_name);
                    data_path
                }
                Err(error) => {
                    error!("{}", error);
                    PathBuf::new()
                }
            };

            let mut old_position = None;

            if audio_backend_state_path.ends_with(audio_backend_state_name) {
                match get_audio_backend_state(&audio_backend_state_path) {
                    Ok(audio_backend_state) => {
                        shuffle = audio_backend_state.shuffle_mode;
                        repeat = audio_backend_state.repeat_mode;
                        volume = audio_backend_state.volume;
                        old_position = match audio_backend_state.current {
                            0 => None,
                            _ => Some(audio_backend_state.position),
                        };
                        // How fast is recovery? Can it interfere at startup?
                        if let Err(error) = db_sender_audio.send(DBRequest::AudioBackendRecover(
                            audio_backend_state.history,
                            audio_backend_state.current,
                            audio_backend_state.queue,
                        )) {
                            error!("mpv: failed to send AudioBackendRecover: {error}");
                        }
                    }
                    Err(error) => {
                        error!("{}", error);
                    }
                }
            }

            // Create an instance of mpv
            let mpv = Mpv::with_initializer(|init| {
                init.set_option("idle", true)?;
                init.set_option("really-quiet", true)?;
                // When a track has embedded cover art, mpv shows it in a floating window.
                // `audio-display` set to `no` disables this in mpv >= 0.40.
                // `cover-art-auto` set to `no` disables this inlegacy mpv.
                // Each is ignored on the other side's mpv version.
                // TODO: is there any situation where mpv < 0.40 is targeted?
                let _ = init.set_option("audio-display", "no");
                let _ = init.set_option("cover-art-auto", "no");
                let _ = init.set_option("volume", volume as i64);
                // Audio Output driver selection
                /*if let Some(a) = &ao {
                    init.set_option("ao", a.as_str())?;
                }
                // Set a socket for ipc communication
                if let Some(p) = &ipc {
                    init.set_option("input-ipc-server", p.as_str())?;
                }*/
                Ok(())
            })
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e.to_string()))
            .unwrap();

            // Track the last state notified to the media metadata interface to avoid duplicate signals.
            let mut last_notified_track: i64 = -1;
            let mut last_notified_playing: Option<bool> = None;
            let mut last_notified_position: i64 = -1;

            loop {
                if shutdown_flag.load(Ordering::SeqCst) {
                    println!("Audio backend received shutdown flag");
                    let playback_position = mpv_playback_time(&mpv).unwrap_or(0);
                    let _ = mpv_should_play(&mpv, false);
                    let audio_backend_state = AudioBackendState {
                        volume,
                        position: playback_position,
                        shuffle_mode: shuffle,
                        repeat_mode: repeat.clone(),
                        current: current.id,
                        queue: ids_from_audiotracks(&queue),
                        history: ids_from_audiotracks(&history),
                    };
                    set_audio_backend_state(
                        &audio_backend_state_name,
                        &audio_backend_state_path,
                        audio_backend_state,
                    );
                    return;
                }

                // Wait for mediaplayer event or user input
                let mpv_event = mpv.wait_event(0.05);
                let audio_request = audio_receiver.try_recv();
                let db_data = db_data_receiver.try_recv();
                let media_request = media_receiver.try_recv();

                let mut audio_state = AudioState {
                    is_playing: None,
                    is_muted: None,
                    volume: None,
                    output: None,
                    position: None,
                    shuffle_mode: None,
                    repeat_mode: None,
                    current_track: None,
                    queue: None,
                    history: None,
                };

                let mut write_audio_backend_state = false;

                match audio_request {
                    Ok(result) => match result {
                        AudioRequest::PlayPause(should_play) => {
                            if current.id != 0 {
                                let _ = mpv_should_play(&mpv, should_play);
                                write_audio_backend_state = true;
                            } else {
                                debug!("Nothing to play/pause");
                            }
                        }
                        AudioRequest::Next => {
                            if !queue.is_empty() {
                                state_hint = mpv_set_index_or(&mpv, history.len(), true);
                            } else {
                                mpv_stop(&mpv);
                                state_hint = StateHint::Next;
                                audio_state.current_track = Some(0);
                                write_audio_backend_state = true;
                            }
                        }
                        AudioRequest::Prev => {
                            if !history.is_empty() {
                                state_hint = mpv_set_index_or(&mpv, history.len() - 1, false);
                            } else {
                                mpv_stop(&mpv);
                                state_hint = StateHint::Prev;
                                audio_state.current_track = Some(0);
                                write_audio_backend_state = true;
                            }
                        }
                        AudioRequest::QueueJump(index) => {
                            // Move current into history, discard all others before selected queue index
                            // Move selected queue index into current.
                            match usize::try_from(index) {
                                Ok(index) => {
                                    if queue.len() > index {
                                        mpv_empty_queue(&mpv, queue.len());

                                        // remove entries from queue up to index
                                        queue.drain(0..index);
                                        create_shuffled_queue(&mut shuffled_queue, &queue, shuffle);
                                        // pin the jump target to the front so it is the track mpv plays next
                                        if let Some(front) = queue.first() {
                                            if let Some(target) = shuffled_queue
                                                .iter()
                                                .position(|track| track.id == front.id)
                                            {
                                                shuffled_queue.swap(0, target);
                                            }
                                        }
                                        mpv_append_files(&mpv, &shuffled_queue);

                                        state_hint = mpv_set_index_or(&mpv, history.len(), true);
                                        mpv_should_play(&mpv, true);
                                        // TODO: always update current_track in StartFile/EndFile event?
                                        audio_state.queue = Some(ids_from_audiotracks(&queue));
                                    } else {
                                        mpv_stop(&mpv);
                                    }
                                }
                                Err(e) => {
                                    error!("mpv: QueueJump got invalid index {index}: {e}");
                                }
                            }

                            write_audio_backend_state = true;
                        }
                        AudioRequest::QueueMove(vec_ids) => {
                            // vec_ids contains the track_ids in the new order
                            let mut new_queue = vec![];

                            for id in vec_ids {
                                match queue.iter().position(|i| i.id == id) {
                                    Some(index) => new_queue.push(queue[index].clone()),
                                    None => {
                                        error!("mpv: QueueMove got unknown track id {id}");
                                    }
                                }
                            }

                            mpv_empty_queue(&mpv, queue.len());
                            queue = new_queue;
                            create_shuffled_queue(&mut shuffled_queue, &queue, shuffle);

                            mpv_append_files(&mpv, &shuffled_queue);

                            write_audio_backend_state = true;
                            audio_state.queue = Some(ids_from_audiotracks(&queue));
                        }
                        AudioRequest::QueueRemove(mut indices) => {
                            // easier than using mpv command "playlist-remove" with index
                            mpv_empty_queue(&mpv, queue.len());

                            // sort indices then remove in descending order
                            indices.sort();
                            for index in indices.iter().rev() {
                                match usize::try_from(*index) {
                                    Ok(index) if index < queue.len() => {
                                        queue.remove(index);
                                    }
                                    Ok(_) => {} // out of range: nothing to remove
                                    Err(e) => {
                                        error!("mpv: QueueRemove got invalid index {index}: {e}");
                                    }
                                }
                            }

                            create_shuffled_queue(&mut shuffled_queue, &queue, shuffle);
                            mpv_append_files(&mpv, &shuffled_queue);
                            mpv_repeat_queue_fix(&mpv, &repeat, &queue, &current);

                            audio_state.queue = Some(ids_from_audiotracks(&queue));
                            write_audio_backend_state = true;
                        }
                        AudioRequest::HistoryJump(index) => {
                            // Move current into history.
                            // Move selected history_id into current.
                            match usize::try_from(index) {
                                Ok(index) => {
                                    if history.len() > index {
                                        mpv_empty_queue(&mpv, queue.len());

                                        queue.insert(0, history[index].clone());
                                        // ensure jump target is played next
                                        shuffled_queue.insert(0, history[index].clone());

                                        mpv_append_files(&mpv, &shuffled_queue);
                                        mpv_repeat_queue_fix(&mpv, &repeat, &queue, &current);

                                        state_hint = mpv_set_index_or(&mpv, history.len(), true);
                                        mpv_should_play(&mpv, true);

                                        audio_state.queue = Some(ids_from_audiotracks(&queue));
                                    } else {
                                        mpv_stop(&mpv);
                                    }
                                }
                                Err(e) => {
                                    error!("mpv: HistoryJump got invalid index {index}: {e}");
                                }
                            }

                            write_audio_backend_state = true;
                        }
                        AudioRequest::HistoryRemove => {
                            mpv_empty_history(&mpv, history.len());

                            history.clear();

                            write_audio_backend_state = true;
                            audio_state.history = Some(vec![]);
                        }
                        AudioRequest::Mute(new_mute) => {
                            if let Err(e) = mpv.set_property("mute", new_mute) {
                                error!("mpv: mute failed: {e}");
                            } else {
                                audio_state.is_muted = Some(new_mute);
                            }
                        }
                        AudioRequest::Volume(new_volume) => {
                            if let Err(e) = mpv.set_property("volume", new_volume as f64) {
                                error!("mpv: volume failed: {e}");
                            } else {
                                volume = new_volume;
                                audio_state.volume = Some(volume);
                                debug!("{}", volume);
                                write_audio_backend_state = true;
                            }
                        }
                        AudioRequest::Output(_index) => {
                            // TODO: set output
                            write_audio_backend_state = true;
                        }
                        AudioRequest::Seek(time) => {
                            // Absolute position, in ms (mpv_seek_position converts
                            // to mpv's seconds internally).
                            let _ = mpv_seek_position(&mpv, time as f64);
                            write_audio_backend_state = true;
                        }
                        AudioRequest::Shuffle(new_shuffle) => {
                            mpv_empty_queue(&mpv, shuffled_queue.len());
                            create_shuffled_queue(&mut shuffled_queue, &queue, new_shuffle);
                            mpv_append_files(&mpv, &shuffled_queue);

                            write_audio_backend_state = true;
                            shuffle = new_shuffle;
                            audio_state.shuffle_mode = Some(shuffle);
                        }
                        AudioRequest::Repeat(new_repeat) => {
                            mpv_set_repeat_mode(&mpv, &new_repeat);
                            mpv_repeat_queue_fix(&mpv, &new_repeat, &queue, &current);

                            write_audio_backend_state = true;
                            repeat = new_repeat;
                            audio_state.repeat_mode = Some(repeat.clone());
                        }
                        AudioRequest::Init => {
                            audio_state.is_muted = Some(mpv_is_muted(&mpv));
                            audio_state.volume = Some(volume);
                            //audio_state.output = Some(...);
                            audio_state.shuffle_mode = Some(shuffle);
                            audio_state.repeat_mode = Some(repeat.clone());
                            audio_state.current_track = Some(current.id);
                            audio_state.queue = Some(ids_from_audiotracks(&queue));
                            audio_state.history = Some(ids_from_audiotracks(&history));
                        }
                    },
                    Err(_) => {
                        // receiving on an empty channel error
                        //error!("Error: {e}");
                    }
                }

                match media_request {
                    Ok(result) => match result {
                        MediaInterfaceRequest::PlayPause => {
                            if current.id != 0 {
                                let should_play = !mpv_is_playing(&mpv);
                                let _ = mpv_should_play(&mpv, should_play);
                                write_audio_backend_state = true;
                                audio_state.is_playing = Some(should_play);
                            } else {
                                debug!("media_request: nothing to play/pause");
                            }
                        }
                        MediaInterfaceRequest::Next => {
                            if !queue.is_empty() {
                                state_hint = mpv_set_index_or(&mpv, history.len(), true);
                            } else {
                                mpv_stop(&mpv);
                                state_hint = StateHint::Next;
                                audio_state.current_track = Some(0);
                                write_audio_backend_state = true;
                            }
                        }
                        MediaInterfaceRequest::Prev => {
                            if !history.is_empty() {
                                state_hint = mpv_set_index_or(&mpv, history.len() - 1, false);
                            } else {
                                mpv_stop(&mpv);
                                state_hint = StateHint::Prev;
                                audio_state.current_track = Some(0);
                                write_audio_backend_state = true;
                            }
                        }
                        MediaInterfaceRequest::Seek(position_ms) => {
                            let _ = mpv_seek_position(&mpv, position_ms as f64);
                            write_audio_backend_state = true;
                        }
                        MediaInterfaceRequest::TrackChanged(track_id) => {
                            // Request metadata for the new track from the database backend.
                            if let Err(error) =
                                db_sender_audio.send(DBRequest::MediaInterfaceMetadata(track_id))
                            {
                                error!(
                                    "media_request: failed to send MediaInterfaceMetadata request: {error}"
                                );
                            }
                        }
                    },
                    Err(_) => {
                        // receiving on an empty channel error
                    }
                }

                match mpv_event {
                    Some(Ok(result)) => {
                        match result {
                            Event::StartFile => {
                                debug!("StartFile");
                                let title = mpv
                                    .get_property::<String>("media-title")
                                    .unwrap_or_default();
                                debug!("mpv: start playing: {}", title);

                                if let Some(pos) = mpv_get_playlist_pos(&mpv) {
                                    debug!("Playlist Position: {pos}");
                                    if current.id == 0 && pos != -1 {
                                        match state_hint {
                                            StateHint::Prev => {
                                                current = history.pop().unwrap();
                                                audio_state.history =
                                                    Some(ids_from_audiotracks(&history));
                                            }
                                            _ => {
                                                // None or Next
                                                current = shuffled_queue.remove(0);
                                                remove_track_by_id(&mut queue, current.id);
                                                audio_state.queue =
                                                    Some(ids_from_audiotracks(&queue));
                                            }
                                        }
                                        audio_state.current_track = Some(current.id);
                                        write_audio_backend_state = true;
                                    }
                                    mpv_repeat_queue_fix(&mpv, &repeat, &queue, &current);
                                }
                            }
                            Event::EndFile(_) => {
                                debug!("EndFile");
                                let location = match mpv.get_property::<String>("filename") {
                                    Ok(name) => name,
                                    _ => "".to_string(),
                                };
                                debug!("File: {}\nCurrent: {}", location, current.location);
                                //mpv_print_playlist(&mpv);

                                /*
                                EndFile event handles updating:
                                        queue, current_track, history

                                      For previous it should always go back to the last track of the history.
                                      No matter repeat or shuffle mode.
                                      This will cause RepeatQueue to include this history track for the repetition.
                                 */

                                if let Some(pos) = mpv_get_playlist_pos(&mpv) {
                                    debug!("Playlist Position: {pos}");
                                    // TODO: Update current_track, history, queue
                                    if pos == -1 {
                                        match state_hint {
                                            StateHint::Prev => {
                                                // move current into queue, history should be empty
                                                queue.insert(0, current.clone());
                                                create_shuffled_queue(
                                                    &mut shuffled_queue,
                                                    &queue,
                                                    shuffle,
                                                );

                                                if !history.is_empty() {
                                                    error!(
                                                        "pos = -1, hint = Prev, but history not empty...?"
                                                    );
                                                }
                                                audio_state.queue =
                                                    Some(ids_from_audiotracks(&queue));
                                            }
                                            _ => {
                                                // Auto advance of mpv or next
                                                // move current into history, queue should be empty
                                                history.push(current.clone());

                                                if !queue.is_empty() {
                                                    error!(
                                                        "pos = -1, hint = Next/None, but queue is not empty...?"
                                                    );
                                                }
                                                audio_state.history =
                                                    Some(ids_from_audiotracks(&history));
                                            }
                                        }
                                        current = empty_track();
                                        audio_state.current_track = Some(current.id);
                                    } else {
                                        match state_hint {
                                            StateHint::Prev => {
                                                // move current into queue, last in history into current
                                                queue.insert(0, current.clone());
                                                create_shuffled_queue(
                                                    &mut shuffled_queue,
                                                    &queue,
                                                    shuffle,
                                                );

                                                if !history.is_empty() {
                                                    current = history.pop().unwrap();
                                                } else {
                                                    current = empty_track();
                                                }
                                            }
                                            _ => {
                                                // Auto advance of mpv or next
                                                // move current into history, first in queue into current
                                                history.push(current.clone());

                                                if !shuffled_queue.is_empty() {
                                                    current = shuffled_queue.remove(0);
                                                    remove_track_by_id(&mut queue, current.id);

                                                    if repeat == RepeatMode::RepeatQueue {
                                                        if let Some(old_current) = history.last() {
                                                            mpv_empty_queue(&mpv, queue.len());
                                                            queue.push(old_current.clone());
                                                            create_shuffled_queue(
                                                                &mut shuffled_queue,
                                                                &queue,
                                                                shuffle,
                                                            );
                                                            mpv_append_files(&mpv, &shuffled_queue);

                                                            audio_state.queue =
                                                                Some(ids_from_audiotracks(&queue));
                                                        }
                                                    }
                                                } else {
                                                    current = empty_track();
                                                }
                                            }
                                        }
                                        audio_state.current_track = Some(current.id);
                                        audio_state.queue = Some(ids_from_audiotracks(&queue));
                                        audio_state.history = Some(ids_from_audiotracks(&history));
                                    }
                                } else {
                                    debug!("No playlist position to be found... ?");
                                    audio_state.current_track = Some(0);
                                }

                                state_hint = StateHint::None;

                                // EndFile always triggers write
                                write_audio_backend_state = true;
                            }
                            Event::Shutdown => {
                                debug!("mpv: mpv is shutting down");

                                // Shutdown always triggers write
                                write_audio_backend_state = true;
                            }
                            _ => {} // tick / property / reply / log events: not needed
                        }
                    }
                    Some(Err(e)) => {
                        error!("mpv: event failed: {e}")
                    }
                    None => {}
                }

                match db_data {
                    Ok(result) => match result {
                        DBData::Play(audiotracks) => {
                            mpv_empty_queue(&mpv, queue.len());

                            queue.clear();
                            queue.extend(audiotracks);
                            create_shuffled_queue(&mut shuffled_queue, &queue, shuffle);

                            // Load the queue
                            mpv_append_files(&mpv, &shuffled_queue);

                            // Start playback
                            state_hint = mpv_set_index_or(&mpv, history.len(), true);
                            mpv_should_play(&mpv, true);

                            write_audio_backend_state = true;
                            audio_state.queue = Some(ids_from_audiotracks(&queue));
                        }
                        DBData::QueueInsert(audiotracks, opt_index) => {
                            // TODO: cleaner would be to perform queue insertions using mpv command/property
                            mpv_empty_queue(&mpv, queue.len());

                            match opt_index {
                                Some(index) => {
                                    queue.splice(index..index, audiotracks);
                                }
                                None => {
                                    queue.extend(audiotracks);
                                }
                            }

                            create_shuffled_queue(&mut shuffled_queue, &queue, shuffle);
                            mpv_append_files(&mpv, &shuffled_queue);

                            write_audio_backend_state = true;
                            audio_state.queue = Some(ids_from_audiotracks(&queue));
                        }
                        DBData::AudioBackendRecover(
                            opt_history_audiotracks,
                            opt_current_audiotracks,
                            opt_queue_audiotracks,
                        ) => {
                            if let Some(history_audiotracks) = opt_history_audiotracks {
                                for audiotrack in history_audiotracks.iter() {
                                    mpv_append_file(&mpv, &audiotrack);
                                    history.push(audiotrack.clone());
                                }

                                audio_state.history = Some(ids_from_audiotracks(&history));
                            }

                            if let Some(current_audiotracks) = opt_current_audiotracks {
                                // Current audiotrack is vector with single entry by design
                                mpv_append_file(&mpv, &current_audiotracks[0]);
                                current = current_audiotracks[0].clone();

                                audio_state.current_track = Some(current.id);
                            }

                            // Set the current track as active
                            let _ = mpv_should_mute(&mpv, true);
                            let _ = mpv_set_index(&mpv, history.len() as i64);
                            mpv_should_play(&mpv, true);

                            // Recover old playback position
                            if let Some(position) = old_position {
                                mpv_recover_oldposition(&mpv, position as f64);
                                old_position = None;
                            }
                            // Ensure player is paused
                            mpv_should_play(&mpv, false);
                            mpv_should_mute(&mpv, false);

                            if let Some(queue_audiotracks) = opt_queue_audiotracks {
                                queue.extend(queue_audiotracks);
                                create_shuffled_queue(&mut shuffled_queue, &queue, shuffle);
                                mpv_append_files(&mpv, &shuffled_queue);

                                audio_state.queue = Some(ids_from_audiotracks(&queue));
                            }

                            mpv_set_repeat_mode(&mpv, &repeat);
                        }
                    },
                    Err(_) => {
                        // receiving on an empty channel error
                        //error!("Error: {e}");
                    }
                }

                let playback_position = match mpv_playback_time(&mpv) {
                    Some(time) => time,
                    None => 0,
                };

                // Not required for every action, but for many
                if write_audio_backend_state {
                    let audio_backend_state = AudioBackendState {
                        volume: volume,
                        position: playback_position,
                        shuffle_mode: shuffle,
                        repeat_mode: repeat.clone(),
                        current: current.id,
                        queue: ids_from_audiotracks(&queue),
                        history: ids_from_audiotracks(&history),
                    };
                    set_audio_backend_state(
                        &audio_backend_state_name,
                        &audio_backend_state_path,
                        audio_backend_state,
                    );
                }

                audio_state.is_playing = Some(mpv_is_playing(&mpv));
                audio_state.position = Some(playback_position);

                // Notify the media metadata interface about track and playback changes.
                if let Some(current_track) = audio_state.current_track {
                    if current_track != last_notified_track {
                        last_notified_track = current_track;
                        let _ = media_track_sender
                            .send(MediaInterfaceChanges::TrackChanged(current_track));
                    }
                }
                if let Some(is_playing) = audio_state.is_playing {
                    if Some(is_playing) != last_notified_playing {
                        last_notified_playing = Some(is_playing);
                        let _ = media_track_sender
                            .send(MediaInterfaceChanges::PlaybackChanged(is_playing));
                    }
                }
                // Notify the media metadata interface about position changes, at most once per second.
                if playback_position != last_notified_position {
                    last_notified_position = playback_position;
                    let _ = media_track_sender
                        .send(MediaInterfaceChanges::PositionChanged(playback_position));
                }

                let _ = app.emit("audio_state", audio_state).unwrap();
            }
        }
    })
}
