//! Arbor's own app updates: check the GitHub release feed, download the signed bundle, and
//! swap it in and relaunch. The UI drives every step; nothing downloads or restarts on its own.
//!
//! The feed (`latest.json`) and the `.app.tar.gz` it points to are published by
//! `release-macos.yml`, signed with the updater key whose public half is in `tauri.conf.json`.

use std::sync::{Arc, Mutex, MutexGuard};

use serde::Serialize;
use tauri::ipc::Channel;
use tauri::{AppHandle, Manager, State};
use tauri_plugin_updater::{Update, UpdaterExt};

use crate::job_scheduler::{JobScheduler, SyncState};
use crate::jobs::JobHub;
use crate::worker_pool::WorkerPool;

/// The update found by the last check, and its downloaded bytes once fetched.
#[derive(Default)]
pub struct AppUpdateState {
    inner: Mutex<Inner>,
}

#[derive(Default)]
struct Inner {
    update: Option<Update>,
    bytes: Option<Vec<u8>>,
    downloading: bool,
}

impl AppUpdateState {
    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }
}

#[derive(Serialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AppUpdateStatus {
    pub current_version: String,
    /// Null when this build can update itself; otherwise why it can't.
    pub disabled_reason: Option<String>,
}

#[derive(Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct AvailableUpdate {
    pub version: String,
    pub notes: Option<String>,
    /// RFC 3339, when the feed gives one.
    pub date: Option<String>,
}

#[derive(Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct DownloadProgress {
    pub downloaded: u64,
    pub total: Option<u64>,
}

/// Why this build can't update itself, or None when it can. Only release builds on macOS
/// have a feed entry (`darwin-aarch64`); dev builds would replace the cargo target binary.
fn disabled_reason() -> Option<String> {
    if cfg!(debug_assertions) {
        return Some("Updates are off in development builds.".into());
    }
    if !cfg!(target_os = "macos") {
        return Some("In-app updates are available on macOS only.".into());
    }
    None
}

/// Why installing now would interrupt work, or None when it is safe to restart.
pub fn busy_reason(sched: &JobScheduler) -> Option<String> {
    let running = sched.running_ids().len();
    let queued = sched.queued().len();
    if running + queued > 0 {
        let jobs = running + queued;
        return Some(format!(
            "{jobs} job{} still running or waiting. Restart when they finish, or cancel them.",
            if jobs == 1 { " is" } else { "s are" }
        ));
    }
    if sched.commands_running() > 0 {
        return Some("A library change is in progress. Restart when it finishes.".into());
    }
    let syncing = sched
        .known_roots()
        .iter()
        .any(|root| sched.sync_state(root) == SyncState::Syncing);
    if syncing {
        return Some("A library is syncing. Restart when it finishes.".into());
    }
    None
}

#[tauri::command]
pub fn app_update_status(app: AppHandle) -> AppUpdateStatus {
    AppUpdateStatus {
        current_version: app.package_info().version.to_string(),
        disabled_reason: disabled_reason(),
    }
}

#[tauri::command]
pub async fn app_update_check(
    app: AppHandle,
    state: State<'_, AppUpdateState>,
) -> Result<Option<AvailableUpdate>, String> {
    if let Some(reason) = disabled_reason() {
        return Err(reason);
    }
    let updater = app.updater().map_err(|e| e.to_string())?;
    let found = updater.check().await.map_err(|e| e.to_string())?;
    let mut inner = state.lock();
    let Some(update) = found else {
        inner.update = None;
        inner.bytes = None;
        return Ok(None);
    };
    let available = AvailableUpdate {
        version: update.version.clone(),
        notes: update.body.clone().filter(|b| !b.trim().is_empty()),
        date: update.raw_json["pub_date"].as_str().map(str::to_string),
    };
    // Keep a download already made for this same version; a newer release replaces it.
    let same_version = inner.update.as_ref().is_some_and(|u| u.version == update.version);
    if !same_version {
        inner.bytes = None;
    }
    inner.update = Some(update);
    Ok(Some(available))
}

#[tauri::command]
pub async fn app_update_download(
    state: State<'_, AppUpdateState>,
    on_progress: Channel<DownloadProgress>,
) -> Result<(), String> {
    let update = {
        let mut inner = state.lock();
        if inner.downloading {
            return Err("The update is already downloading.".into());
        }
        if inner.bytes.is_some() {
            return Ok(());
        }
        let update = inner.update.clone().ok_or("Check for updates first.")?;
        inner.downloading = true;
        update
    };
    let mut downloaded: u64 = 0;
    let result = update
        .download(
            |chunk, total| {
                downloaded += chunk as u64;
                let _ = on_progress.send(DownloadProgress { downloaded, total });
            },
            || {},
        )
        .await;
    let mut inner = state.lock();
    inner.downloading = false;
    let bytes = result.map_err(|e| e.to_string())?;
    // A check during the download may have found a newer version; keep only matching bytes.
    if inner.update.as_ref().is_some_and(|u| u.version == update.version) {
        inner.bytes = Some(bytes);
        Ok(())
    } else {
        Err("A newer update was found while downloading. Download it again.".into())
    }
}

/// Replace the app with the downloaded update and relaunch. Refuses while jobs or syncs run,
/// and stops the worker servers first so nothing is killed halfway through a write.
#[tauri::command]
pub fn app_update_install(
    app: AppHandle,
    state: State<'_, AppUpdateState>,
    hub: State<'_, JobHub>,
) -> Result<(), String> {
    if let Some(reason) = hub.read(busy_reason) {
        return Err(reason);
    }
    let (update, bytes) = {
        let inner = state.lock();
        let update = inner.update.clone().ok_or("Check for updates first.")?;
        let bytes = inner.bytes.clone().ok_or("Download the update first.")?;
        (update, bytes)
    };
    update.install(bytes).map_err(|e| e.to_string())?;
    if let Some(pool) = app.try_state::<Arc<WorkerPool>>() {
        pool.shutdown();
    }
    app.restart();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idle_scheduler_is_not_busy() {
        let sched = JobScheduler::new(2);
        assert_eq!(busy_reason(&sched), None);
    }

    #[test]
    fn a_running_job_blocks_the_restart() {
        use crate::job_scheduler::{JobKind, JobScope, JobTicket};
        use crate::jobs::JobTrigger;
        let mut sched = JobScheduler::new(2);
        sched.submit(JobTicket {
            id: "j1".into(),
            scope: JobScope::Library { root: "/k".into() },
            selected_at: 1,
            kind: JobKind::Update,
            trigger: JobTrigger::Manual,
        });
        let reason = busy_reason(&sched).expect("busy");
        assert!(reason.starts_with("1 job is still running"), "{reason}");
    }

    #[test]
    fn a_library_wide_command_blocks_the_restart() {
        use crate::job_scheduler::{Admit, JobScope, JobTicket};
        use crate::jobs::JobTrigger;
        // Replace, New lecture and the auto-names are not jobs (`running_ids` leaves them out),
        // but restarting mid-command would stop the worker between its file move and its commit.
        let mut sched = JobScheduler::new(2);
        let admit = sched.submit(JobTicket {
            id: "cmd".into(),
            scope: JobScope::Command { root: "/k".into() },
            selected_at: 1,
            kind: crate::job_scheduler::JobKind::Update,
            trigger: JobTrigger::Manual,
        });
        assert_eq!(admit, Admit::Started);
        assert_eq!(
            busy_reason(&sched).as_deref(),
            Some("A library change is in progress. Restart when it finishes.")
        );
        sched.finish("cmd");
        assert_eq!(busy_reason(&sched), None, "free again once the command ends");
    }

    #[test]
    fn a_sync_in_flight_blocks_the_restart() {
        use crate::job_scheduler::SyncKind;
        let mut sched = JobScheduler::new(2);
        assert!(sched.begin_sync("/k", SyncKind::Manual));
        assert!(busy_reason(&sched).is_some());
    }

    #[test]
    fn shipped_updater_config_parses() {
        // The plugin fails at startup on a bad config, so prove the shipped one loads.
        let conf: serde_json::Value =
            serde_json::from_str(include_str!("../tauri.conf.json")).unwrap();
        let updater: tauri_plugin_updater::Config =
            serde_json::from_value(conf["plugins"]["updater"].clone()).unwrap();
        assert_eq!(updater.endpoints.len(), 1);
        assert!(updater.endpoints[0].as_str().ends_with("/releases/latest/download/latest.json"));
        assert!(!updater.pubkey.is_empty());
    }

    #[test]
    fn dev_builds_cannot_update() {
        // Tests build with debug assertions on.
        assert!(disabled_reason().is_some());
    }
}
