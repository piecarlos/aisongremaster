#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

mod audio_engine;
mod mastering_dsp;

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use audio_engine::{AudioEngine, DeckBuffer};
use mastering_dsp::{analyze_file_native, master_file_native, MasterParams};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tao::dpi::LogicalSize;
use tao::event::{Event, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder};
use tao::window::{Icon, WindowBuilder};
use wry::http::{header::CONTENT_TYPE, Response};
use wry::{DragDropEvent, WebViewBuilder};

const EMBED_HTML: &str = include_str!("../ui/index.html");
const EMBED_CSS: &str = include_str!("../ui/styles.css");
const EMBED_JS: &str = include_str!("../ui/app.js");
const ICON_RGBA_64: &[u8] = include_bytes!("../assets/icon_64x64.rgba");

fn load_window_icon() -> Option<Icon> {
    Icon::from_rgba(ICON_RGBA_64.to_vec(), 64, 64).ok()
}

enum UserEvent {
    JsEvent(String),
}

#[derive(Debug, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
enum IpcCommand {
    InitInfo,
    PickFiles,
    OpenOutput,
    LoadTrack {
        path: String,
    },
    ClearDecks,
    Analyze {
        path: String,
    },
    Master {
        path: String,
        params: MasterParams,
    },
    BatchMaster {
        paths: Vec<String>,
        params: MasterParams,
    },
    PlayDeck {
        deck: String,
    },
    SetPlaying {
        playing: bool,
    },
    Cue,
    Seek {
        fraction: f32,
    },
    SetCrossfader {
        value: f32,
    },
    ToggleLoop,
}

#[derive(Serialize)]
struct FileMeta {
    name: String,
    path: String,
    size_mb: f64,
}

fn emit(proxy: &tao::event_loop::EventLoopProxy<UserEvent>, event: &str, payload: Value) {
    let msg = json!({ "event": event, "payload": payload }).to_string();
    let script = format!("window.__onRustEvent && window.__onRustEvent({msg});");
    let _ = proxy.send_event(UserEvent::JsEvent(script));
}

fn is_audio_file(path: &Path) -> bool {
    matches!(
        path.extension()
            .and_then(|e| e.to_str())
            .map(|s| s.to_lowercase())
            .as_deref(),
        Some("mp3" | "wav" | "flac" | "ogg" | "m4a" | "aac")
    )
}

fn file_meta(path: &Path) -> FileMeta {
    let size_mb = std::fs::metadata(path)
        .map(|m| (m.len() as f64 / (1024.0 * 1024.0) * 100.0).round() / 100.0)
        .unwrap_or(0.0);
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("track")
        .to_string();
    FileMeta {
        name,
        path: path.to_string_lossy().to_string(),
        size_mb,
    }
}

/// Default user output directory:
/// - Windows: %USERPROFILE%\Documents\AI Song Remaster
/// - Linux/macOS: $HOME/Documents/AI Song Remaster (or $HOME/AI Song Remaster)
fn default_user_root_dir() -> PathBuf {
    #[cfg(target_os = "windows")]
    let base = {
        let home = std::env::var("USERPROFILE").unwrap_or_else(|_| ".".to_string());
        PathBuf::from(home).join("Documents")
    };
    #[cfg(not(target_os = "windows"))]
    let base = {
        let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_string());
        let docs = PathBuf::from(&home).join("Documents");
        if docs.exists() {
            docs
        } else {
            PathBuf::from(home)
        }
    };
    let root = base.join("AI Song Remaster");
    let _ = std::fs::create_dir_all(root.join("output"));
    root
}

fn open_folder_in_file_manager(path: &Path) {
    #[cfg(target_os = "windows")]
    let _ = Command::new("explorer").arg(path).spawn();
    #[cfg(target_os = "linux")]
    let _ = Command::new("xdg-open").arg(path).spawn();
    #[cfg(target_os = "macos")]
    let _ = Command::new("open").arg(path).spawn();
}

fn detect_ui_dir() -> Option<PathBuf> {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(parent) = exe.parent() {
            let candidate = parent.join("ui");
            if candidate.join("index.html").exists() {
                return Some(candidate);
            }
        }
    }
    None
}

fn main() -> wry::Result<()> {
    let user_root_dir = Arc::new(default_user_root_dir());
    let output_dir = Arc::new(user_root_dir.join("output"));
    let ui_dir = detect_ui_dir();
    let audio = Arc::new(AudioEngine::new());

    let event_loop = EventLoopBuilder::<UserEvent>::with_user_event().build();
    let proxy = event_loop.create_proxy();

    let window = WindowBuilder::new()
        .with_title("AI Song Remaster")
        .with_window_icon(load_window_icon())
        .with_inner_size(LogicalSize::new(1280.0, 780.0))
        .with_min_inner_size(LogicalSize::new(1060.0, 680.0))
        .build(&event_loop)
        .expect("Failed to create window");

    // 30 FPS telemetry push
    {
        let shared = audio.shared.clone();
        let proxy_tel = proxy.clone();
        thread::spawn(move || {
            let mut last_playing = false;
            let mut idle_decay_ticks = 0_u32;
            loop {
                thread::sleep(Duration::from_millis(33));
                let playing = shared.playing.load(Ordering::Relaxed);
                if playing {
                    idle_decay_ticks = 20;
                }
                if playing || last_playing || idle_decay_ticks > 0 {
                    if !playing && idle_decay_ticks > 0 {
                        idle_decay_ticks -= 1;
                    }
                    last_playing = playing;
                    let (vu_a_l, vu_a_r, vu_b_l, vu_b_r) = shared.vu_levels();
                    emit(
                        &proxy_tel,
                        "telemetry",
                        json!({
                            "playing": playing,
                            "pos": shared.position_sec(),
                            "dur": shared.duration_sec(),
                            "xf": shared.crossfader(),
                            "loop": shared.loop_enabled.load(Ordering::Relaxed),
                            "vuAL": vu_a_l,
                            "vuAR": vu_a_r,
                            "vuBL": vu_b_l,
                            "vuBR": vu_b_r,
                        }),
                    );
                }
            }
        });
    }

    let ipc_root = user_root_dir.clone();
    let ipc_out = output_dir.clone();
    let ipc_audio = audio.clone();
    let ipc_proxy = proxy.clone();
    let dnd_proxy = proxy.clone();

    #[cfg(target_os = "windows")]
    let app_url = "http://app.localhost/index.html";
    #[cfg(not(target_os = "windows"))]
    let app_url = "app://localhost/index.html";

    let builder = WebViewBuilder::new()
        .with_custom_protocol("app".into(), move |_id, request| {
            let path = request.uri().path().trim_start_matches('/');
            let file_name = if path.is_empty() { "index.html" } else { path };
            let (mime, fallback) = match file_name {
                "styles.css" => ("text/css; charset=utf-8", EMBED_CSS),
                "app.js" => ("application/javascript; charset=utf-8", EMBED_JS),
                _ => ("text/html; charset=utf-8", EMBED_HTML),
            };

            let body: Vec<u8> = ui_dir
                .as_ref()
                .and_then(|dir| std::fs::read(dir.join(file_name)).ok())
                .unwrap_or_else(|| fallback.as_bytes().to_vec());

            Response::builder()
                .header(CONTENT_TYPE, mime)
                .body(body.into())
                .unwrap()
        })
        .with_ipc_handler(move |req| {
            let body = req.body();
            let Ok(cmd) = serde_json::from_str::<IpcCommand>(body) else {
                return;
            };
            match cmd {
                IpcCommand::InitInfo => {
                    emit(
                        &ipc_proxy,
                        "init_info",
                        json!({
                            "outputDir": ipc_root.to_string_lossy().to_string(),
                        }),
                    );
                }
                IpcCommand::OpenOutput => {
                    let _ = std::fs::create_dir_all(&*ipc_out);
                    open_folder_in_file_manager(&ipc_out);
                }
                IpcCommand::PickFiles => {
                    let p = ipc_proxy.clone();
                    thread::spawn(move || {
                        if let Some(files) = rfd::FileDialog::new()
                            .add_filter("Audio", &["mp3", "wav", "flac", "ogg", "m4a", "aac"])
                            .pick_files()
                        {
                            let metas: Vec<FileMeta> = files
                                .iter()
                                .filter(|f| is_audio_file(f))
                                .map(|f| file_meta(f))
                                .collect();
                            if !metas.is_empty() {
                                emit(&p, "files_added", json!(metas));
                            }
                        }
                    });
                }
                IpcCommand::ClearDecks => {
                    ipc_audio.shared.playing.store(false, Ordering::Relaxed);
                    ipc_audio.shared.frame_pos.store(0, Ordering::Relaxed);
                    if let Ok(mut g) = ipc_audio.shared.deck_a.write() {
                        *g = None;
                    }
                    if let Ok(mut g) = ipc_audio.shared.deck_b.write() {
                        *g = None;
                    }
                }
                IpcCommand::LoadTrack { path } => {
                    ipc_audio.shared.playing.store(false, Ordering::Relaxed);
                    ipc_audio.shared.frame_pos.store(0, Ordering::Relaxed);
                    ipc_audio.shared.set_crossfader(0.0);
                    if let Ok(mut g) = ipc_audio.shared.deck_b.write() {
                        *g = None;
                    }
                    let shared = ipc_audio.shared.clone();
                    let p = ipc_proxy.clone();
                    thread::spawn(move || {
                        let pb = PathBuf::from(&path);
                        match DeckBuffer::load_from_file(&pb) {
                            Ok(buf) => {
                                let wl = buf.waveform_l.clone();
                                let wr = buf.waveform_r.clone();
                                let dur = buf.samples.len() as f32 / (2.0 * 44100.0);
                                if let Ok(mut g) = shared.deck_a.write() {
                                    *g = Some(Arc::new(buf));
                                }
                                emit(
                                    &p,
                                    "deck_a_loaded",
                                    json!({ "path": path, "waveL": wl, "waveR": wr, "dur": dur }),
                                );
                            }
                            Err(e) => emit(&p, "error", json!({ "message": e })),
                        }
                    });
                }
                IpcCommand::Analyze { path } => {
                    let p = ipc_proxy.clone();
                    thread::spawn(move || match analyze_file_native(Path::new(&path)) {
                        Ok(metrics) => emit(&p, "analyzed", json!(metrics)),
                        Err(e) => emit(&p, "error", json!({ "message": e })),
                    });
                }
                IpcCommand::Master { path, params } => {
                    let out_dir = ipc_out.clone();
                    let shared = ipc_audio.shared.clone();
                    let p = ipc_proxy.clone();
                    thread::spawn(move || {
                        let start = Instant::now();
                        match master_file_native(Path::new(&path), &out_dir, &params) {
                            Ok(res) => {
                                let elapsed_ms = start.elapsed().as_millis();
                                let wl = res.mastered_buffer.waveform_l.clone();
                                let wr = res.mastered_buffer.waveform_r.clone();
                                if let Ok(mut g) = shared.deck_b.write() {
                                    *g = Some(Arc::new(res.mastered_buffer));
                                }
                                emit(
                                    &p,
                                    "mastered",
                                    json!({
                                        "source_path": path,
                                        "output_files": res.output_files,
                                        "before": res.before,
                                        "after": res.after,
                                        "waveBL": wl,
                                        "waveBR": wr,
                                        "elapsed_ms": elapsed_ms,
                                    }),
                                );
                            }
                            Err(e) => emit(&p, "error", json!({ "message": e })),
                        }
                    });
                }
                IpcCommand::BatchMaster { paths, params } => {
                    let out_dir = ipc_out.clone();
                    let p = ipc_proxy.clone();
                    thread::spawn(move || {
                        let start = Instant::now();
                        let mut done_paths = Vec::new();
                        let mut outputs = Vec::new();
                        for path in paths {
                            match master_file_native(Path::new(&path), &out_dir, &params) {
                                Ok(res) => {
                                    done_paths.push(path);
                                    outputs.extend(res.output_files);
                                }
                                Err(e) => {
                                    emit(&p, "error", json!({ "message": e }));
                                    return;
                                }
                            }
                        }
                        emit(
                            &p,
                            "batch_done",
                            json!({
                                "done_paths": done_paths,
                                "output_files": outputs,
                                "elapsed_ms": start.elapsed().as_millis(),
                            }),
                        );
                    });
                }
                IpcCommand::PlayDeck { deck } => {
                    let playing = ipc_audio.shared.playing.load(Ordering::Relaxed);
                    let xf = ipc_audio.shared.crossfader();
                    if deck == "b" {
                        let has_b = ipc_audio
                            .shared
                            .deck_b
                            .read()
                            .map(|g| g.is_some())
                            .unwrap_or(false);
                        if !has_b {
                            return;
                        }
                        if playing && xf > 0.7 {
                            ipc_audio.shared.playing.store(false, Ordering::Relaxed);
                        } else {
                            ipc_audio.shared.set_crossfader(1.0);
                            ipc_audio.shared.playing.store(true, Ordering::Relaxed);
                        }
                    } else {
                        let has_a = ipc_audio
                            .shared
                            .deck_a
                            .read()
                            .map(|g| g.is_some())
                            .unwrap_or(false);
                        if !has_a {
                            return;
                        }
                        if playing && xf < 0.3 {
                            ipc_audio.shared.playing.store(false, Ordering::Relaxed);
                        } else {
                            ipc_audio.shared.set_crossfader(0.0);
                            ipc_audio.shared.playing.store(true, Ordering::Relaxed);
                        }
                    }
                }
                IpcCommand::SetPlaying { playing } => {
                    ipc_audio.shared.playing.store(playing, Ordering::Relaxed);
                }
                IpcCommand::Cue => {
                    ipc_audio.shared.playing.store(false, Ordering::Relaxed);
                    ipc_audio.shared.frame_pos.store(0, Ordering::Relaxed);
                }
                IpcCommand::Seek { fraction } => {
                    ipc_audio.shared.seek_fraction(fraction);
                }
                IpcCommand::SetCrossfader { value } => {
                    ipc_audio.shared.set_crossfader(value);
                }
                IpcCommand::ToggleLoop => {
                    let cur = ipc_audio.shared.loop_enabled.load(Ordering::Relaxed);
                    ipc_audio.shared.loop_enabled.store(!cur, Ordering::Relaxed);
                }
            }
        })
        .with_drag_drop_handler(move |ev| {
            match ev {
                DragDropEvent::Enter { .. } => {
                    emit(&dnd_proxy, "drag_hover", json!({ "hovering": true }));
                }
                DragDropEvent::Leave => {
                    emit(&dnd_proxy, "drag_hover", json!({ "hovering": false }));
                }
                DragDropEvent::Drop { paths, .. } => {
                    emit(&dnd_proxy, "drag_hover", json!({ "hovering": false }));
                    let metas: Vec<FileMeta> = paths
                        .iter()
                        .filter(|f| is_audio_file(f))
                        .map(|f| file_meta(f))
                        .collect();
                    if !metas.is_empty() {
                        emit(&dnd_proxy, "files_added", json!(metas));
                    }
                }
                _ => {}
            }
            true
        })
        .with_url(app_url);

    #[cfg(target_os = "linux")]
    let webview = {
        use tao::platform::unix::WindowExtUnix;
        use wry::WebViewBuilderExtUnix;
        let vbox = window.default_vbox().expect("GTK default vbox missing");
        builder.build_gtk(vbox)?
    };
    #[cfg(not(target_os = "linux"))]
    let webview = builder.build(&window)?;

    event_loop.run(move |event, _, control_flow| {
        *control_flow = ControlFlow::Wait;
        match event {
            Event::WindowEvent {
                event: WindowEvent::CloseRequested,
                ..
            } => *control_flow = ControlFlow::Exit,
            Event::UserEvent(UserEvent::JsEvent(script)) => {
                let _ = webview.evaluate_script(&script);
            }
            _ => {}
        }
    });
}
