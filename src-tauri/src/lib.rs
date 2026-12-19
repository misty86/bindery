pub mod aac;
mod config;
pub mod convert;
pub mod cue;
pub mod decode;
pub mod mp4;
pub mod probe;
mod queue;
mod serve;
mod update;

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use rayon::prelude::*;
use serde::Serialize;
use tauri::{AppHandle, Manager, State};
use tauri_plugin_dialog::{DialogExt, MessageDialogButtons, MessageDialogKind};

use config::Config;
use convert::{Book, Quality};
use probe::Probe;
use queue::Queue;

pub struct AppState {
    cfg: Mutex<Config>,
    cfg_path: PathBuf,
    cache: PathBuf,
    /// Probed files, keyed by path; reused while size and mtime match.
    probes: Mutex<HashMap<PathBuf, (u64, Option<SystemTime>, Arc<Probe>)>>,
    /// Files the webview may load (added audio, chosen covers).
    allowed: Mutex<HashSet<PathBuf>>,
}

impl AppState {
    fn allow(&self, p: &Path) {
        self.allowed.lock().unwrap().insert(p.to_path_buf());
    }

    pub fn allowed(&self, p: &Path) -> bool {
        self.allowed.lock().unwrap().contains(p)
    }

    fn probe(&self, path: &Path) -> Result<Arc<Probe>, String> {
        let meta = std::fs::metadata(path).map_err(|e| format!("{}: {e}", path.display()))?;
        let key = (meta.len(), meta.modified().ok());
        if let Some((len, mtime, p)) = self.probes.lock().unwrap().get(path) {
            if (*len, *mtime) == key {
                return Ok(p.clone());
            }
        }
        let p = Arc::new(probe::probe(path)?);
        self.probes.lock().unwrap().insert(path.to_path_buf(), (key.0, key.1, p.clone()));
        Ok(p)
    }
}

#[tauri::command]
fn get_config(state: State<'_, AppState>) -> Config {
    state.cfg.lock().unwrap().clone()
}

#[tauri::command]
fn save_config(state: State<'_, AppState>, cfg: Config) -> Result<(), String> {
    cfg.save(&state.cfg_path)?;
    *state.cfg.lock().unwrap() = cfg;
    Ok(())
}

#[tauri::command]
async fn pick_audio(app: AppHandle) -> Vec<String> {
    let mut exts: Vec<&str> = decode::AUDIO_EXTS.to_vec();
    exts.push("cue");
    app.dialog()
        .file()
        .add_filter("Аудио", &exts)
        .blocking_pick_files()
        .unwrap_or_default()
        .into_iter()
        .map(|p| p.to_string())
        .collect()
}

#[tauri::command]
async fn pick_folder(app: AppHandle) -> Option<String> {
    app.dialog().file().blocking_pick_folder().map(|p| p.to_string())
}

#[tauri::command]
async fn pick_image(app: AppHandle, state: State<'_, AppState>) -> Result<Option<String>, String> {
    let p = app.dialog().file().add_filter("Картинка", &["jpg", "jpeg", "png"]).blocking_pick_file();
    Ok(p.map(|p| {
        let s = p.to_string();
        state.allow(Path::new(&s));
        s
    }))
}

/// Make a dropped image usable as a cover.
#[tauri::command]
fn use_image(state: State<'_, AppState>, path: String) -> bool {
    let p = PathBuf::from(&path);
    let ok = probe::is_image(&p) && p.is_file();
    if ok {
        state.allow(&p);
    }
    ok
}

/// A pasted image: saved to the cache, returns its path.
#[tauri::command]
fn save_image(state: State<'_, AppState>, bytes: Vec<u8>) -> Result<String, String> {
    let ext = if bytes.starts_with(b"\x89PNG") { "png" } else { "jpg" };
    let dir = state.cache.join("covers");
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let stamp = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0);
    let p = dir.join(format!("pasted-{stamp}.{ext}"));
    std::fs::write(&p, bytes).map_err(|e| e.to_string())?;
    state.allow(&p);
    Ok(p.to_string_lossy().into_owned())
}

#[derive(Serialize)]
struct Added {
    files: Vec<Probe>,
    errors: Vec<String>,
    /// A cover found next to the files or inside them.
    cover: Option<String>,
}

/// Dropped or picked paths → audio files in order, measured and tagged.
#[tauri::command]
async fn add_paths(state: State<'_, AppState>, paths: Vec<String>) -> Result<Added, String> {
    let paths: Vec<PathBuf> = paths.into_iter().map(PathBuf::from).collect();
    let state = state.inner();
    let files = probe::expand(&paths);
    let results: Vec<Result<Arc<Probe>, String>> = files.par_iter().map(|p| state.probe(p)).collect();
    let mut out = Added { files: Vec::new(), errors: Vec::new(), cover: None };
    for r in results {
        match r {
            Ok(p) => {
                state.allow(Path::new(&p.path));
                out.files.push((*p).clone());
            }
            Err(e) => out.errors.push(e),
        }
    }
    if let Some(first) = out.files.first() {
        let dir = Path::new(&first.path).parent().map(Path::to_path_buf);
        out.cover = dir
            .and_then(|d| probe::folder_cover(&d).or_else(|| d.parent().and_then(probe::folder_cover)))
            .map(|p| p.to_string_lossy().into_owned())
            .or_else(|| out.files.iter().find(|f| f.has_cover).map(|f| f.path.clone()));
        if let Some(c) = &out.cover {
            state.allow(Path::new(c));
        }
    }
    if out.files.is_empty() && out.errors.is_empty() {
        out.errors.push("Среди перетащенного нет аудиофайлов".into());
    }
    Ok(out)
}

#[derive(Serialize)]
struct QualityInfo {
    rate: u32,
    channels: u32,
    error: Option<String>,
}

/// What the encoder will make of these settings for these files.
#[tauri::command]
fn check_quality(state: State<'_, AppState>, paths: Vec<String>, quality: Quality) -> QualityInfo {
    let files: Vec<Arc<Probe>> = paths.iter().filter_map(|p| state.probe(Path::new(p)).ok()).collect();
    let s = convert::settings(&files, &quality);
    let error = aac::Encoder::new(&s).err().map(|_| {
        "Кодер не принимает такое сочетание: попробуйте другой битрейт, частоту или профиль".to_string()
    });
    QualityInfo { rate: s.rate, channels: s.channels, error }
}

/// Windows-illegal characters (also unsafe on macOS for '/' and ':').
fn sanitize(name: &str) -> String {
    let s: String = name.chars().map(|c| if "<>:\"/\\|?*".contains(c) || c.is_control() { '_' } else { c }).collect();
    let s = s.trim().trim_end_matches('.').trim().to_string();
    if s.is_empty() { "Книга".into() } else { s }
}

#[tauri::command]
async fn enqueue(app: AppHandle, state: State<'_, AppState>, mut book: Book) -> Result<u64, String> {
    let files: Vec<Arc<Probe>> =
        book.files.iter().map(|p| state.probe(Path::new(p))).collect::<Result<_, _>>()?;
    let out = PathBuf::from(&book.output);
    let dir = out.parent().filter(|d| !d.as_os_str().is_empty()).ok_or("Не выбрана папка для сохранения")?;
    let stem = out.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    book.output = dir.join(format!("{}.m4b", sanitize(&stem))).to_string_lossy().into_owned();
    let q = app.state::<Arc<Queue>>();
    let id = q.add(book, files);
    queue::emit(&app);
    Ok(id)
}

#[tauri::command]
fn queue_state(q: State<'_, Arc<Queue>>) -> Vec<queue::JobView> {
    q.views()
}

#[tauri::command]
fn queue_action(app: AppHandle, q: State<'_, Arc<Queue>>, action: String, id: Option<u64>) {
    match (action.as_str(), id) {
        ("pause", Some(id)) => q.set_paused(id, true),
        ("resume", Some(id)) => q.set_paused(id, false),
        ("cancel", Some(id)) => q.cancel(id),
        ("remove", Some(id)) => q.remove(id),
        ("pause_all", _) => q.pause_all(true),
        ("resume_all", _) => q.pause_all(false),
        ("cancel_all", _) => q.cancel_all(),
        ("clear", _) => q.clear_finished(),
        _ => {}
    }
    queue::emit(&app);
}

/// Paths given on the command line ("Open with", files dropped on the app icon),
/// and whether to convert them right away (`--convert`).
#[tauri::command]
fn startup_paths() -> (Vec<String>, bool) {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let convert = args.iter().any(|a| a == "--convert");
    (args.into_iter().filter(|a| !a.starts_with('-') && Path::new(a).exists()).collect(), convert)
}

/// Show a file in Explorer / Finder.
#[tauri::command]
fn reveal(path: String) -> Result<(), String> {
    let p = PathBuf::from(&path);
    #[cfg(windows)]
    let r = {
        use std::os::windows::process::CommandExt;
        let mut arg = std::ffi::OsString::from("/select,\"");
        arg.push(p.as_os_str());
        arg.push("\"");
        std::process::Command::new("explorer").raw_arg(arg).spawn()
    };
    #[cfg(target_os = "macos")]
    let r = std::process::Command::new("open").arg("-R").arg(&p).spawn();
    #[cfg(not(any(windows, target_os = "macos")))]
    let r = std::process::Command::new("xdg-open").arg(p.parent().unwrap_or(&p)).spawn();
    r.map(|_| ()).map_err(|e| e.to_string())
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .register_asynchronous_uri_scheme_protocol("bindery", |ctx, req, responder| {
            let app = ctx.app_handle().clone();
            std::thread::spawn(move || responder.respond(serve::handle(&app, &req)));
        })
        .setup(|app| {
            let cfg_path = app.path().app_config_dir()?.join("config.json");
            let cache = app.path().app_cache_dir()?;
            let cfg = Config::load(&cfg_path);
            // Leftovers of a run that was killed mid-conversion.
            let _ = std::fs::remove_dir_all(std::env::temp_dir().join("bindery"));
            app.manage(AppState {
                cfg: Mutex::new(cfg),
                cfg_path,
                cache,
                probes: Mutex::new(HashMap::new()),
                allowed: Mutex::new(HashSet::new()),
            });
            app.manage(Arc::new(Queue::default()));
            queue::start(app.handle().clone());
            Ok(())
        })
        // Closing mid-conversion loses the book in progress: ask first.
        .on_window_event(|window, event| {
            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                let app = window.app_handle().clone();
                if !app.state::<Arc<Queue>>().busy() {
                    return;
                }
                api.prevent_close();
                app.dialog()
                    .message("Идёт конвертация. Закрыть Bindery и прервать её?")
                    .title("Bindery")
                    .kind(MessageDialogKind::Warning)
                    .buttons(MessageDialogButtons::OkCancelCustom("Закрыть".into(), "Отмена".into()))
                    .show(move |close| {
                        if close {
                            app.state::<Arc<Queue>>().cancel_all();
                            app.exit(0);
                        }
                    });
            }
        })
        .invoke_handler(tauri::generate_handler![
            update::check_update,
            update::install_update,
            get_config,
            save_config,
            pick_audio,
            pick_folder,
            pick_image,
            use_image,
            save_image,
            add_paths,
            check_quality,
            enqueue,
            queue_state,
            queue_action,
            startup_paths,
            reveal
        ])
        .run(tauri::generate_context!())
        .expect("error while running Bindery");
}
