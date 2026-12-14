//! Tauri shell: commands that call /core, plus logging. No download logic lives here.

use std::{
    path::{Path, PathBuf},
    sync::Mutex,
    time::Duration,
};

use tauri::{AppHandle, Emitter, Manager, RunEvent, State};
use udl_core::{
    Queue, Task,
    engine::torrent::{FileStatus, SeedRules, TorrentEngine},
    net::{NetStatus, Route, WarpStatus},
};
use uuid::Uuid;

type Res<T> = Result<T, String>;

fn err(e: impl std::fmt::Display) -> String {
    e.to_string()
}

fn torrents(queue: &Queue) -> Res<&std::sync::Arc<TorrentEngine>> {
    queue
        .torrent()
        .ok_or_else(|| "Torrents are unavailable; see the log for why.".to_owned())
}

/// Returns the core library version, so the UI can show that it reaches /core.
#[tauri::command]
fn core_version() -> &'static str {
    udl_core::version()
}

/// Adds one link, magnet or .torrent path, saved into folder `dest`.
#[tauri::command]
async fn add(queue: State<'_, Queue>, input: String, dest: String) -> Res<Task> {
    queue.add(&input, Path::new(&dest)).await.map_err(err)
}

#[tauri::command]
async fn pause(queue: State<'_, Queue>, id: Uuid) -> Res<()> {
    queue.pause(id).await.map_err(err)
}

#[tauri::command]
async fn resume(queue: State<'_, Queue>, id: Uuid) -> Res<()> {
    queue.resume(id).await.map_err(err)
}

/// The stall doctor's fix: retry a stalled HTTP download now, or look for peers again.
#[tauri::command]
async fn retry_now(queue: State<'_, Queue>, id: Uuid) -> Res<()> {
    queue.retry_now(id).await.map_err(err)
}

#[tauri::command]
async fn remove(queue: State<'_, Queue>, id: Uuid, delete_files: bool) -> Res<()> {
    queue.remove(id, delete_files).await.map_err(err)
}

#[tauri::command]
fn list(queue: State<'_, Queue>) -> Vec<Task> {
    queue.list()
}

/// Files of a torrent task, once its file list is known.
#[tauri::command]
fn files(queue: State<'_, Queue>, id: Uuid) -> Res<Vec<FileStatus>> {
    torrents(&queue)?.files(id).map_err(err)
}

#[tauri::command]
async fn set_files(queue: State<'_, Queue>, id: Uuid, files: Vec<usize>) -> Res<()> {
    torrents(&queue)?
        .set_files(id, &files)
        .await
        .map_err(|e| format!("{e:#}"))
}

#[tauri::command]
fn seed_rules(queue: State<'_, Queue>) -> Res<SeedRules> {
    Ok(torrents(&queue)?.seed_rules())
}

#[tauri::command]
fn set_seed_rules(queue: State<'_, Queue>, rules: SeedRules) -> Res<()> {
    torrents(&queue)?.set_seed_rules(rules).map_err(err)
}

#[tauri::command]
fn warp_status(queue: State<'_, Queue>) -> WarpStatus {
    queue.warp_status()
}

#[tauri::command]
fn route(queue: State<'_, Queue>) -> Route {
    queue.route()
}

#[tauri::command]
fn net_status(queue: State<'_, Queue>) -> NetStatus {
    queue.net_status()
}

#[tauri::command]
fn set_warp_only(queue: State<'_, Queue>, on: bool) -> Res<()> {
    queue.set_warp_only(on).map_err(err)
}

#[tauri::command]
fn upload_cap(queue: State<'_, Queue>) -> Res<String> {
    queue.upload_cap().map_err(err)
}

/// "auto", "off" or bytes per second.
#[tauri::command]
fn set_upload_cap(queue: State<'_, Queue>, cap: String) -> Res<()> {
    queue.set_upload_cap(&cap).map_err(err)
}

/// Turns the built-in VPN on or off. Applies after a restart (`NetStatus::restart_needed`).
#[tauri::command]
fn set_want_tunnel(queue: State<'_, Queue>, on: bool) -> Res<()> {
    queue.set_want_tunnel(on).map_err(err)
}

/// Sets the built-in VPN up with a free Cloudflare WARP device (registered once).
#[tauri::command]
async fn tunnel_enable_warp(queue: State<'_, Queue>) -> Res<()> {
    queue
        .tunnel_enable_warp()
        .await
        .map_err(|e| format!("{e:#}"))
}

/// Sets the built-in VPN up with the text of the user's WireGuard file.
#[tauri::command]
fn tunnel_import(queue: State<'_, Queue>, name: String, conf: String) -> Res<()> {
    queue
        .tunnel_import(&name, &conf)
        .map_err(|e| format!("{e:#}"))
}

#[tauri::command]
fn tunnel_name(queue: State<'_, Queue>) -> Res<Option<String>> {
    queue.tunnel_name().map_err(err)
}

/// Reads the trace page through the current route now ("Check for leaks").
#[tauri::command]
async fn leak_check(queue: State<'_, Queue>) -> Res<WarpStatus> {
    queue.leak_check().await.map_err(|e| format!("{e:#}"))
}

/// Restarts the app so a new route applies; the exit handler saves the queue first.
#[tauri::command]
fn restart(app: AppHandle) {
    app.request_restart();
}

#[tauri::command]
fn max_active(queue: State<'_, Queue>) -> usize {
    queue.max_active()
}

#[tauri::command]
async fn set_max_active(queue: State<'_, Queue>, n: usize) -> Res<()> {
    queue.set_max_active(n).await.map_err(err)
}

#[tauri::command]
fn download_limit(queue: State<'_, Queue>) -> u64 {
    queue.download_limit()
}

#[tauri::command]
fn set_download_limit(queue: State<'_, Queue>, bps: u64) -> Res<u64> {
    queue.set_download_limit(bps).map_err(err)?;
    Ok(queue.download_limit())
}

/// Saves the settings file in the Downloads folder; returns its path.
#[tauri::command]
fn export_settings(app: AppHandle, queue: State<'_, Queue>) -> Res<String> {
    let path = app
        .path()
        .download_dir()
        .map_err(err)?
        .join("uni-downloader-settings.json");
    std::fs::write(&path, queue.export_settings().map_err(err)?).map_err(err)?;
    Ok(path.to_string_lossy().into_owned())
}

/// Applies the text of a settings file.
#[tauri::command]
async fn import_settings(queue: State<'_, Queue>, json: String) -> Res<()> {
    queue
        .import_settings(&json)
        .await
        .map_err(|e| format!("{e:#}"))
}

/// The folder new downloads go to: the one the user chose last, else Downloads.
#[tauri::command]
fn default_dir(app: AppHandle, queue: State<'_, Queue>) -> Res<String> {
    dest_dir(&app, &queue).map(|p| p.to_string_lossy().into_owned())
}

#[tauri::command]
fn set_default_dir(queue: State<'_, Queue>, dir: String) -> Res<()> {
    queue.set_setting("dest", &dir).map_err(err)
}

fn dest_dir(app: &AppHandle, queue: &Queue) -> Res<PathBuf> {
    match queue.setting("dest").map_err(err)? {
        Some(d) => Ok(d.into()),
        None => app.path().download_dir().map_err(err),
    }
}

/// Adds the magnet links and .torrent files the app was opened with (a click on a magnet
/// link in the browser, or a double-click on a .torrent file).
fn open_args(app: &AppHandle, args: Vec<String>) {
    let wanted: Vec<String> = args
        .into_iter()
        .skip(1)
        .filter(|a| {
            let l = a.to_ascii_lowercase();
            l.starts_with("magnet:") || l.trim_matches('"').ends_with(".torrent")
        })
        .collect();
    if wanted.is_empty() {
        return;
    }
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        let queue = app.state::<Queue>();
        let dest = match dest_dir(&app, &queue) {
            Ok(d) => d,
            Err(e) => return tracing::warn!(error = %e, "no folder for opened links"),
        };
        for a in wanted {
            if let Err(e) = queue.add(&a, &dest).await {
                let _ = app.emit("notice", e.to_string());
            }
        }
        let _ = app.emit("task-updated", queue.list());
    });
}

/// Logs to stderr in development and to `uni-downloader.log` in the app data folder.
/// The log starts over once it passes 5 MB.
fn init_logging(dir: &Path) {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| "info,librqbit=warn".into());
    let builder = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_ansi(false);
    let path = dir.join("uni-downloader.log");
    if std::fs::metadata(&path).is_ok_and(|m| m.len() > 5_000_000) {
        let _ = std::fs::rename(&path, dir.join("uni-downloader.old.log"));
    }
    let file = std::fs::create_dir_all(dir).and_then(|_| {
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
    });
    match file {
        Ok(f) => builder.with_writer(Mutex::new(f)).init(),
        Err(_) => builder.init(),
    }
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        // First: a second launch (magnet click, .torrent double-click) hands its
        // arguments to this one and exits.
        .plugin(tauri_plugin_single_instance::init(|app, args, _cwd| {
            if let Some(w) = app.get_webview_window("main") {
                let _ = w.unminimize();
                let _ = w.set_focus();
            }
            open_args(app, args);
        }))
        .plugin(tauri_plugin_deep_link::init())
        .plugin(tauri_plugin_opener::init())
        .setup(|app| {
            let data = app.path().app_data_dir()?;
            init_logging(&data);
            tracing::info!(version = udl_core::version(), "starting");
            let queue = tauri::async_runtime::block_on(Queue::open(&data))?;
            app.manage(queue.clone());
            open_args(app.handle(), std::env::args().collect());
            let handle = app.handle().clone();
            let mut warp = queue.subscribe_warp();
            tauri::async_runtime::spawn(async move {
                let mut every = tokio::time::interval(Duration::from_secs(1));
                loop {
                    every.tick().await;
                    let _ = handle.emit("task-updated", queue.list());
                    let _ = handle.emit("net-status", queue.net_status());
                    if warp.has_changed().unwrap_or(false) {
                        let _ = handle.emit("warp-changed", warp.borrow_and_update().clone());
                    }
                }
            });
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            core_version,
            add,
            pause,
            resume,
            retry_now,
            remove,
            list,
            files,
            set_files,
            seed_rules,
            set_seed_rules,
            default_dir,
            set_default_dir,
            warp_status,
            route,
            net_status,
            set_warp_only,
            upload_cap,
            set_upload_cap,
            set_want_tunnel,
            tunnel_enable_warp,
            tunnel_import,
            tunnel_name,
            leak_check,
            restart,
            max_active,
            set_max_active,
            download_limit,
            set_download_limit,
            export_settings,
            import_settings
        ])
        .build(tauri::generate_context!())
        .expect("error while building tauri application")
        .run(|app, event| {
            if let RunEvent::Exit = event
                && let Some(queue) = app.try_state::<Queue>()
            {
                tauri::async_runtime::block_on(queue.shutdown());
            }
        });
}
