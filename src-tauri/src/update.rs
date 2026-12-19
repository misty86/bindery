//! In-app updates from GitHub releases. The release carries `latest.json`
//! (version, notes, download URL and signature per platform); the updater
//! only installs packages signed with the key whose public half is in
//! tauri.conf.json. After installing, the app restarts into the new version
//! (on Windows the installer does that itself).

use serde::Serialize;
use tauri::{AppHandle, Emitter};
use tauri_plugin_updater::UpdaterExt;

#[derive(Serialize)]
pub struct Available {
    version: String,
    notes: Option<String>,
}

#[tauri::command]
pub async fn check_update(app: AppHandle) -> Result<Option<Available>, String> {
    let update = app
        .updater()
        .map_err(|e| e.to_string())?
        .check()
        .await
        .map_err(|e| e.to_string())?;
    Ok(update.map(|u| Available { version: u.version.clone(), notes: u.body.clone() }))
}

/// Downloads and installs the latest version, emitting `update-progress`
/// (percent, or null when the size is unknown), then restarts.
#[tauri::command]
pub async fn install_update(app: AppHandle) -> Result<(), String> {
    let update = app
        .updater()
        .map_err(|e| e.to_string())?
        .check()
        .await
        .map_err(|e| e.to_string())?
        .ok_or("Обновлений нет")?;
    let events = app.clone();
    let mut got = 0u64;
    let mut shown = None;
    update
        .download_and_install(
            move |chunk, total| {
                got += chunk as u64;
                let pct = total.filter(|&t| t > 0).map(|t| (got * 100 / t).min(100) as u8);
                if pct != shown {
                    shown = pct;
                    let _ = events.emit("update-progress", pct);
                }
            },
            || {},
        )
        .await
        .map_err(|e| e.to_string())?;
    app.restart();
}
