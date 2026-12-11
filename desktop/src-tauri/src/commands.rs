use crate::auth_cache;
use crate::db;
use crate::usage_cache;
use crate::job_scheduler::{Admit, JobKind, JobScope, JobTicket, LaunchSpec, RemoveOnDrop};
use crate::jobs::{self, JobHub, JobTrigger, ManualSync};
use crate::reading_state;
use crate::search::{self, SearchHit};
use crate::secrets::{self, OsSecretStore};
use crate::remote_job::RemoteOps;
use crate::settings::{self, Settings, SshWorker};
use crate::transport::{map_ssh_error, validate_ssh, WorkerTransport};
use crate::watch::WatchState;
use crate::worker;
use crate::worker_pool::{self, WorkerPool};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::Instant;
use tauri::ipc::Channel;
use tauri::Manager;

async fn spawn_blocking_cmd<T, F>(f: F) -> Result<T, String>
where
    F: FnOnce() -> Result<T, String> + Send + 'static,
    T: Send + 'static,
{
    tauri::async_runtime::spawn_blocking(f)
        .await
        .map_err(|e| e.to_string())?
}

async fn spawn_blocking_cmd_unit<F>(f: F) -> Result<(), String>
where
    F: FnOnce() -> Result<(), String> + Send + 'static,
{
    spawn_blocking_cmd(f).await
}

fn non_empty_provider(provider: Option<String>) -> Option<String> {
    provider
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

fn default_provider_id(provider: Option<String>) -> String {
    non_empty_provider(provider).unwrap_or_else(|| "codex".to_string())
}

fn cached_auth_with(
    app: &tauri::AppHandle,
    transport: &WorkerTransport,
    provider_id: &str,
    force: bool,
    now: Instant,
) -> Result<serde_json::Value, String> {
    let key = auth_cache::auth_cache_key(transport, provider_id);
    if let Some(hit) = auth_cache::get_cached(&key, now, force) {
        return Ok(hit);
    }
    let auth = match transport {
        WorkerTransport::Local => run_worker_json_app(
            app,
            &["check-auth", "--provider", provider_id],
        )?,
        WorkerTransport::Ssh { .. } => {
            worker::run_remote_check_auth(app, transport, provider_id)?
        }
    };
    if auth.get("authenticated").is_some() {
        auth_cache::store_cached(&key, now, auth.clone());
    }
    Ok(auth)
}

fn cached_auth(
    app: &tauri::AppHandle,
    transport: &WorkerTransport,
    provider_id: &str,
    force: bool,
) -> Result<serde_json::Value, String> {
    cached_auth_with(app, transport, provider_id, force, Instant::now())
}

fn worker_env_pairs(app: &tauri::AppHandle, sub_args: &[&str]) -> Vec<(String, String)> {
    let settings = settings::load(app);
    let store = OsSecretStore;
    secrets::worker_env_for_sub_args(sub_args, &store, &settings)
}

/// Run a worker command and read its JSON result. A command that runs in a library may have
/// committed and synced (grading, a card, class settings): when it did and the sync
/// conflicted, the library is held before anything else can start in it (Q39).
pub(crate) fn run_worker_json_app(
    app: &tauri::AppHandle,
    sub_args: &[&str],
) -> Result<serde_json::Value, String> {
    let result = run_worker_json_app_unchecked(app, sub_args);
    if let (Some(root), Some(hub)) = (worker::root_arg(sub_args), app.try_state::<JobHub>()) {
        hub.note_worker_result(root, &result, app);
    }
    result
}

fn run_worker_json_app_unchecked(
    app: &tauri::AppHandle,
    sub_args: &[&str],
) -> Result<serde_json::Value, String> {
    let pairs = worker_env_pairs(app, sub_args);
    if worker_pool::serve_eligible(sub_args)
        && std::env::var("ARBOR_WORKER_NO_SERVE").as_deref() != Ok("1")
    {
        let pool = app.state::<Arc<WorkerPool>>();
        let env: HashMap<String, String> = pairs
            .iter()
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect();
        return pool.request(
            &repo_dir(app),
            sub_args,
            env,
            worker::worker_deadline(sub_args),
        );
    }
    let refs: Vec<(&str, &str)> = pairs
        .iter()
        .map(|(key, value)| (key.as_str(), value.as_str()))
        .collect();
    worker::run_worker_json(&repo_dir(app), sub_args, &refs)
}

fn run_worker_json_inherit(
    app: &tauri::AppHandle,
    sub_args: &[&str],
) -> Result<serde_json::Value, String> {
    if worker_pool::serve_eligible(sub_args)
        && std::env::var("ARBOR_WORKER_NO_SERVE").as_deref() != Ok("1")
    {
        let pool = app.state::<Arc<WorkerPool>>();
        return pool.request(
            &repo_dir(app),
            sub_args,
            HashMap::new(),
            worker::worker_deadline(sub_args),
        );
    }
    worker::run_worker_json(&repo_dir(app), sub_args, &[])
}

fn default_skill_index_source(app: &tauri::AppHandle) -> Result<PathBuf, String> {
    let mut dir = repo_dir(app);
    loop {
        let candidate = dir.join("marketplace").join("index.json");
        if candidate.is_file() {
            return Ok(candidate);
        }
        if !dir.pop() {
            break;
        }
    }
    Err("default marketplace index was not found".to_string())
}

fn skill_index_source_path(app: &tauri::AppHandle, settings: &Settings) -> Result<PathBuf, String> {
    let explicit = settings.skill_index_source.trim();
    if explicit.is_empty() {
        default_skill_index_source(app)
    } else {
        Ok(PathBuf::from(explicit))
    }
}

fn skills_data_base() -> PathBuf {
    if let Ok(xdg) = std::env::var("XDG_DATA_HOME") {
        let trimmed = xdg.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        return PathBuf::from(home).join(".local").join("share");
    }
    PathBuf::from(".")
}

fn skill_install_dir(skill_id: &str, commit: &str) -> PathBuf {
    skills_data_base()
        .join("arbor")
        .join("skills")
        .join(skill_id)
        .join(commit)
}

fn annotate_skill_index_installed(index: &mut serde_json::Value) {
    let Some(packages) = index.get_mut("packages").and_then(|v| v.as_array_mut()) else {
        return;
    };
    for pkg in packages.iter_mut() {
        let Some(obj) = pkg.as_object_mut() else {
            continue;
        };
        let id = obj.get("id").and_then(|v| v.as_str()).unwrap_or("");
        let commit = obj.get("commit").and_then(|v| v.as_str()).unwrap_or("");
        let installed = skill_install_dir(id, commit).is_dir();
        obj.insert("installed".to_string(), serde_json::Value::Bool(installed));
    }
}

fn fetch_skill_index(app: &tauri::AppHandle) -> Result<serde_json::Value, String> {
    let settings = settings::load(app);
    let source = skill_index_source_path(app, &settings)?;
    let source_str = source.to_string_lossy().into_owned();
    let ref_str = settings.skill_index_ref.trim();
    if ref_str.is_empty() {
        run_worker_json_inherit(
            app,
            &["skill-index", "--source", source_str.as_str()],
        )
    } else {
        run_worker_json_inherit(
            app,
            &[
                "skill-index",
                "--source",
                source_str.as_str(),
                "--ref",
                ref_str,
            ],
        )
    }
}

fn index_package_by_id<'a>(
    index: &'a serde_json::Value,
    id: &str,
) -> Result<&'a serde_json::Value, String> {
    let packages = index
        .get("packages")
        .and_then(|v| v.as_array())
        .ok_or_else(|| "invalid skill index".to_string())?;
    packages
        .iter()
        .find(|p| p.get("id").and_then(|v| v.as_str()) == Some(id))
        .ok_or_else(|| format!("skill package not in index: {id}"))
}

fn permission_sets_equal(grant: &[String], index: &[serde_json::Value]) -> bool {
    let mut a: Vec<&str> = grant.iter().map(String::as_str).collect();
    let mut b: Vec<&str> = index
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    a.sort_unstable();
    b.sort_unstable();
    a == b
}

pub(crate) fn repo_dir(app: &tauri::AppHandle) -> PathBuf {
    let resource_dir = app.path().resource_dir().ok();
    let current_dir = std::env::current_dir().ok();
    let current_exe = std::env::current_exe().ok();
    #[cfg(debug_assertions)]
    let cargo_manifest_dir = Some(PathBuf::from(env!("CARGO_MANIFEST_DIR")));
    #[cfg(not(debug_assertions))]
    let cargo_manifest_dir = None::<PathBuf>;
    worker::resolve_repo_dir(
        &|k| std::env::var(k).ok(),
        resource_dir.as_deref(),
        current_dir.as_deref(),
        current_exe.as_deref(),
        cargo_manifest_dir.as_deref(),
    )
}

#[tauri::command]
pub async fn check_auth(
    app: tauri::AppHandle,
    provider: Option<String>,
    force: Option<bool>,
) -> Result<serde_json::Value, String> {
    spawn_blocking_cmd(move || {
        let provider_id = default_provider_id(provider);
        cached_auth(
            &app,
            &WorkerTransport::Local,
            &provider_id,
            force.unwrap_or(false),
        )
    })
    .await
}

fn cached_provider_usage_with(
    app: &tauri::AppHandle,
    provider_id: &str,
    force: bool,
    now: Instant,
) -> Result<serde_json::Value, String> {
    let key = usage_cache::usage_cache_key(provider_id);
    if let Some(hit) = usage_cache::get_cached(&key, now, force) {
        return Ok(hit);
    }
    let stdin_body = serde_json::to_string(&serde_json::json!({ "provider": provider_id }))
        .map_err(|e| e.to_string())?;
    let pairs = worker_env_pairs(app, &["usage"]);
    let refs: Vec<(&str, &str)> = pairs
        .iter()
        .map(|(key, value)| (key.as_str(), value.as_str()))
        .collect();
    let value = worker::run_worker_json_with_stdin(
        &repo_dir(app),
        &["usage"],
        &stdin_body,
        &refs,
        worker::worker_deadline(&["usage"]),
    )?;
    usage_cache::store_cached(&key, now, value.clone());
    Ok(value)
}

fn cached_provider_usage(
    app: &tauri::AppHandle,
    provider_id: &str,
    force: bool,
) -> Result<serde_json::Value, String> {
    cached_provider_usage_with(app, provider_id, force, Instant::now())
}

#[tauri::command]
pub async fn read_provider_usage(
    app: tauri::AppHandle,
    provider: String,
    force: Option<bool>,
) -> Result<serde_json::Value, String> {
    spawn_blocking_cmd(move || {
        let provider_id = non_empty_provider(Some(provider))
            .unwrap_or_else(|| "codex".to_string());
        cached_provider_usage(&app, &provider_id, force.unwrap_or(false))
    })
    .await
}

#[tauri::command]
pub async fn list_models(
    app: tauri::AppHandle,
    root: Option<String>,
    provider: Option<String>,
) -> Result<serde_json::Value, String> {
    spawn_blocking_cmd(move || {
        let provider_id = non_empty_provider(provider);
        let mut args: Vec<&str> = vec!["list-models"];
        if let Some(r) = root.as_deref() {
            args.push("--root");
            args.push(r);
        }
        if let Some(id) = provider_id.as_deref() {
            args.push("--provider");
            args.push(id);
        }
        run_worker_json_app(&app, &args)
    })
    .await
}

#[tauri::command]
pub async fn list_providers(
    app: tauri::AppHandle,
    root: Option<String>,
) -> Result<serde_json::Value, String> {
    spawn_blocking_cmd(move || {
        let mut args: Vec<&str> = vec!["list-providers"];
        if let Some(r) = root.as_deref() {
            args.push("--root");
            args.push(r);
        }
        run_worker_json_app(&app, &args)
    })
    .await
}

#[tauri::command]
pub async fn plan_update(app: tauri::AppHandle, root: String) -> Result<serde_json::Value, String> {
    spawn_blocking_cmd(move || {
        run_worker_json_app(&app, &["plan-update", "--root", &root])
    })
    .await
}

#[tauri::command]
pub async fn sync_show(app: tauri::AppHandle, root: String) -> Result<serde_json::Value, String> {
    spawn_blocking_cmd(move || {
        run_worker_json_app(&app, &["sync", "--root", &root, "--show"])
    })
    .await
}

#[tauri::command]
pub async fn sync_set_remote(
    app: tauri::AppHandle,
    root: String,
    url: String,
) -> Result<serde_json::Value, String> {
    spawn_blocking_cmd(move || {
        run_worker_json_app(
            &app,
            &["sync", "--root", &root, "--set-remote", url.as_str()],
        )
    })
    .await
}

#[tauri::command]
pub async fn sync_set_shared(
    app: tauri::AppHandle,
    root: String,
    shared: bool,
) -> Result<serde_json::Value, String> {
    spawn_blocking_cmd(move || {
        let flag = if shared { "--shared" } else { "--no-shared" };
        run_worker_json_app(&app, &["sync", "--root", &root, flag])
    })
    .await
}

#[tauri::command]
pub async fn create_shared_library(
    app: tauri::AppHandle,
    root: String,
    name: Option<String>,
) -> Result<serde_json::Value, String> {
    spawn_blocking_cmd(move || {
        let mut args = vec!["library-create", "--root", root.as_str()];
        let name_arg;
        if let Some(ref n) = name {
            name_arg = n.as_str();
            args.push("--name");
            args.push(name_arg);
        }
        run_worker_json_app(&app, &args)
    })
    .await
}

#[tauri::command]
pub async fn join_library(
    app: tauri::AppHandle,
    url: String,
    dest: String,
) -> Result<serde_json::Value, String> {
    spawn_blocking_cmd(move || {
        run_worker_json_app(
            &app,
            &["library-join", "--url", url.as_str(), "--dest", dest.as_str()],
        )
    })
    .await
}

#[tauri::command]
pub async fn library_show(app: tauri::AppHandle, root: String) -> Result<serde_json::Value, String> {
    spawn_blocking_cmd(move || {
        run_worker_json_app(&app, &["library-show", "--root", &root])
    })
    .await
}

#[tauri::command]
pub async fn library_set_members(
    app: tauri::AppHandle,
    root: String,
    members: serde_json::Value,
) -> Result<serde_json::Value, String> {
    spawn_blocking_cmd(move || {
        let members_json = serde_json::to_string(&members).map_err(|e| e.to_string())?;
        run_worker_json_app(
            &app,
            &[
                "library-members",
                "--root",
                root.as_str(),
                "--members",
                members_json.as_str(),
            ],
        )
    })
    .await
}

#[tauri::command]
pub async fn library_set_provider(
    app: tauri::AppHandle,
    root: String,
    id: Option<String>,
    model: Option<String>,
    clear: bool,
) -> Result<serde_json::Value, String> {
    spawn_blocking_cmd(move || {
        if clear {
            return run_worker_json_app(&app, &["library-provider", "--root", &root, "--clear"]);
        }
        let id = id.ok_or_else(|| "provider id is required".to_string())?;
        let model = model.ok_or_else(|| "provider model is required".to_string())?;
        run_worker_json_app(
            &app,
            &[
                "library-provider",
                "--root",
                &root,
                "--id",
                id.as_str(),
                "--model",
                model.as_str(),
            ],
        )
    })
    .await
}

/// Sync now. While the library has running or waiting jobs the sync is owed and runs when
/// the last one ends (`{deferred: true, running: N}`); on an idle library the library is held
/// for the sync and the sync's report comes back, as before. A library held for a sync
/// conflict refuses it: Continue or Abort comes first.
#[tauri::command]
pub async fn sync_now(app: tauri::AppHandle, root: String) -> Result<serde_json::Value, String> {
    spawn_blocking_cmd(move || {
        let hub = app.state::<JobHub>();
        match hub.begin_manual_sync(&root, &app) {
            ManualSync::Deferred { running } => {
                Ok(serde_json::json!({ "deferred": true, "running": running }))
            }
            ManualSync::Refused(message) => Err(message),
            ManualSync::Begun => {
                let result = run_worker_json_app(&app, &["sync", "--root", &root]);
                let run = worker::classify_sync_result(result.clone());
                let next = hub.sync_done(&root, run.outcome, &app);
                worker::advance(&app, next);
                result
            }
        }
    })
    .await
}

/// The sync state of every configured library: `idle`, `queued`, `syncing` or `conflict`, and
/// how many of its jobs run. The state `arbor://sync-state` last announced, for a window that
/// was not listening yet (a library held for a conflict at app start).
#[tauri::command]
pub async fn sync_states(app: tauri::AppHandle) -> Result<Vec<jobs::SyncStateRow>, String> {
    spawn_blocking_cmd(move || {
        let roots: Vec<String> = settings::load(&app)
            .knowledge_roots
            .iter()
            .map(|entry| entry.path.clone())
            .collect();
        Ok(app.state::<JobHub>().sync_states(&roots, &app))
    })
    .await
}

#[tauri::command]
pub async fn sync_resolve(
    app: tauri::AppHandle,
    root: String,
    path: String,
    side: String,
    content: Option<String>,
) -> Result<serde_json::Value, String> {
    spawn_blocking_cmd(move || {
        let mut owned = vec![
            "sync-resolve".to_string(),
            "--root".to_string(),
            root,
            "--path".to_string(),
            path,
            "--side".to_string(),
            side,
        ];
        if let Some(text) = content {
            owned.push("--content".to_string());
            owned.push(text);
        }
        let refs: Vec<&str> = owned.iter().map(String::as_str).collect();
        run_worker_json_app(&app, &refs)
    })
    .await
}

/// Continue a sync after the conflicts were resolved. Runs only while the library is held
/// for a conflict and none of its jobs run; a success releases the library's jobs, a new
/// conflict or a failure keeps it held.
#[tauri::command]
pub async fn sync_continue(app: tauri::AppHandle, root: String) -> Result<serde_json::Value, String> {
    spawn_blocking_cmd(move || {
        let hub = app.state::<JobHub>();
        hub.refresh_conflict_hold(&root, &app);
        hub.check_conflict_action(&root)?;
        let result = run_worker_json_app(&app, &["sync-continue", "--root", &root]);
        let ended = matches!(
            &result,
            Ok(value) if value.get("ok").and_then(|ok| ok.as_bool()) == Some(true)
        );
        if ended {
            let next = hub.conflict_resolved(&root, &app);
            worker::advance(&app, next);
        }
        result
    })
    .await
}

/// Abort a sync conflict: the conflict session is dropped, local commits stay, and the
/// library's jobs resume.
#[tauri::command]
pub async fn sync_abort(app: tauri::AppHandle, root: String) -> Result<serde_json::Value, String> {
    spawn_blocking_cmd(move || {
        let hub = app.state::<JobHub>();
        hub.refresh_conflict_hold(&root, &app);
        hub.check_conflict_action(&root)?;
        let result = run_worker_json_app(&app, &["sync-abort", "--root", &root])?;
        let next = hub.conflict_resolved(&root, &app);
        worker::advance(&app, next);
        Ok(result)
    })
    .await
}

#[tauri::command]
pub async fn skill_index(app: tauri::AppHandle) -> Result<serde_json::Value, String> {
    spawn_blocking_cmd(move || {
        let mut index = fetch_skill_index(&app)?;
        annotate_skill_index_installed(&mut index);
        Ok(index)
    })
    .await
}

#[tauri::command]
pub async fn skill_install(app: tauri::AppHandle, id: String) -> Result<serde_json::Value, String> {
    spawn_blocking_cmd(move || {
        let index = fetch_skill_index(&app)?;
        let entry = index_package_by_id(&index, &id)?;
        let kind = entry
            .get("kind")
            .and_then(|v| v.as_str())
            .ok_or_else(|| "invalid skill index entry".to_string())?;
        if kind != "skill" {
            return Err("provider packages are not installed".to_string());
        }
        let git = entry
            .get("git")
            .and_then(|v| v.as_str())
            .ok_or_else(|| "invalid skill index entry".to_string())?;
        let commit = entry
            .get("commit")
            .and_then(|v| v.as_str())
            .ok_or_else(|| "invalid skill index entry".to_string())?;
        let mut owned = vec![
            "skill-install".to_string(),
            "--git".to_string(),
            git.to_string(),
            "--commit".to_string(),
            commit.to_string(),
            "--id".to_string(),
            id,
        ];
        if let Some(subdir) = entry.get("subdir").and_then(|v| v.as_str()) {
            if !subdir.is_empty() {
                owned.push("--subdir".to_string());
                owned.push(subdir.to_string());
            }
        }
        let refs: Vec<&str> = owned.iter().map(String::as_str).collect();
        run_worker_json_inherit(&app, &refs)
    })
    .await
}

#[tauri::command]
pub async fn skill_uninstall(app: tauri::AppHandle, id: String) -> Result<serde_json::Value, String> {
    spawn_blocking_cmd(move || {
        run_worker_json_inherit(
            &app,
            &["skill-uninstall", "--id", id.as_str()],
        )
    })
    .await
}

#[tauri::command]
pub async fn skill_run(
    app: tauri::AppHandle,
    root: String,
    id: String,
    commit: String,
    course: String,
    export_dir: String,
    confirmed: bool,
) -> Result<serde_json::Value, String> {
    spawn_blocking_cmd(move || {
        if !confirmed {
            return Err("permissions not confirmed".to_string());
        }
        let settings = settings::load(&app);
        let grant = settings
            .skill_grants
            .iter()
            .find(|g| g.id == id && g.commit == commit)
            .ok_or_else(|| "permissions not confirmed".to_string())?;
        let index = fetch_skill_index(&app)?;
        let entry = index_package_by_id(&index, &id)?;
        let index_perms = entry
            .get("permissions")
            .and_then(|v| v.as_array())
            .ok_or_else(|| "invalid skill index entry".to_string())?;
        if !permission_sets_equal(&grant.permissions, index_perms) {
            return Err("permissions not confirmed".to_string());
        }
        let mut owned = vec![
            "skill-run".to_string(),
            "--root".to_string(),
            root,
            "--course".to_string(),
            course,
            "--export-dir".to_string(),
            export_dir,
            "--id".to_string(),
            id,
            "--commit".to_string(),
            commit,
            "--confirmed".to_string(),
        ];
        for perm in &grant.permissions {
            owned.push("--grant".to_string());
            owned.push(perm.clone());
        }
        let refs: Vec<&str> = owned.iter().map(String::as_str).collect();
        run_worker_json_inherit(&app, &refs)
    })
    .await
}

#[tauri::command]
pub async fn read_sync_conflict(root: String) -> Result<serde_json::Value, String> {
    spawn_blocking_cmd(move || {
        let relative = ".arbor/sync-conflict.json";
        let path = resolve_in_root(&root, relative)?;
        let text = std::fs::read_to_string(&path).map_err(|e| e.to_string())?;
        serde_json::from_str(&text).map_err(|e| e.to_string())
    })
    .await
}

pub use crate::job_scheduler::Selection;

#[tauri::command]
pub fn get_settings(app: tauri::AppHandle) -> Settings {
    settings::load(&app)
}

#[tauri::command]
pub async fn save_settings(app: tauri::AppHandle, settings: Settings) -> Result<(), String> {
    spawn_blocking_cmd_unit(move || {
        let prev = settings::load(&app);
        let prev_id = prev.provider_id.trim().to_string();
        settings::save(&app, &settings)?;
        let new_id = settings.provider_id.trim().to_string();
        if prev_id != new_id {
            auth_cache::invalidate_auth(&prev_id);
            auth_cache::invalidate_auth(&new_id);
        }
        // Jobs running at once: applies to jobs started from now on; raising it starts waiting ones.
        let next = app
            .state::<JobHub>()
            .set_cap(usize::from(settings.max_running_jobs), &app);
        worker::advance(&app, next);
        Ok(())
    })
    .await
}

#[tauri::command]
pub async fn test_worker_connection(app: tauri::AppHandle, worker: SshWorker) -> Result<String, String> {
    spawn_blocking_cmd(move || {
        settings::validate_workers(&Settings {
            workers: vec![worker.clone()],
            ..Settings::default()
        })?;
        let transport = worker.to_transport();
        let endpoint = validate_ssh(&transport)?;
        let app_data = app.path().app_data_dir().map_err(|e| e.to_string())?;
        let mut ops = crate::remote_job::SystemRemoteOps::new(endpoint.clone(), &app_data, None)?;
        let mut tokens = endpoint.worker_tokens;
        tokens.push("--version".to_string());
        let mut version = String::new();
        match ops.run(&tokens, &mut |line| version = line.trim().to_string(), None) {
            Ok(0) if !version.is_empty() => Ok(version),
            Ok(0) => Err("worker produced no version".to_string()),
            Ok(code) => Err(map_ssh_error("", code)),
            Err(stderr) => Err(map_ssh_error(&stderr, 255)),
        }
    })
    .await
}

#[tauri::command]
pub async fn set_provider_secret(provider_id: String, secret: String) -> Result<(), String> {
    spawn_blocking_cmd_unit(move || {
        let store = OsSecretStore;
        secrets::set_provider_secret_logic(&store, &provider_id, &secret)?;
        auth_cache::invalidate_auth(&provider_id);
        Ok(())
    })
    .await
}

#[tauri::command]
pub async fn clear_provider_secret(provider_id: String) -> Result<(), String> {
    spawn_blocking_cmd_unit(move || {
        let store = OsSecretStore;
        secrets::clear_provider_secret_logic(&store, &provider_id)?;
        auth_cache::invalidate_auth(&provider_id);
        Ok(())
    })
    .await
}

#[tauri::command]
pub async fn provider_secret_status(provider_id: String) -> Result<String, String> {
    spawn_blocking_cmd(move || {
        let store = OsSecretStore;
        secrets::provider_secret_status_logic(&store, &provider_id)
    })
    .await
}

#[derive(serde::Deserialize, serde::Serialize, Clone)]
pub struct AutoGenerate {
    #[serde(default)]
    pub flashcards: bool,
    #[serde(default)]
    pub quiz: bool,
}

impl Default for AutoGenerate {
    fn default() -> Self {
        Self {
            flashcards: false,
            quiz: false,
        }
    }
}

#[derive(serde::Deserialize, serde::Serialize, Clone)]
pub struct KnowledgeSettings {
    #[serde(default)]
    pub delete_sources_after_digest: bool,
    #[serde(default)]
    pub auto_update: bool,
    /// Retired setting. Old settings.json files still carry it, so it is read
    /// and dropped; it is never written back.
    #[serde(default, skip_serializing)]
    #[allow(dead_code)]
    pub auto_embed: bool,
    #[serde(default = "default_true")]
    pub watch_enabled: bool,
    #[serde(default)]
    pub auto_generate: AutoGenerate,
    #[serde(default)]
    pub sync_after_commit: bool,
}

impl Default for KnowledgeSettings {
    fn default() -> Self {
        Self {
            delete_sources_after_digest: false,
            auto_update: false,
            auto_embed: false,
            watch_enabled: default_true(),
            auto_generate: AutoGenerate::default(),
            sync_after_commit: false,
        }
    }
}

fn default_true() -> bool {
    true
}

#[derive(serde::Serialize)]
pub struct DigestInfo {
    pub title: String,
    pub date: String,
    pub path: String,
    pub unit: Option<String>,
    pub source_path: Option<String>,
}

#[derive(serde::Deserialize)]
struct ArborCourseManifest {
    records: Option<Vec<ArborDigestRecord>>,
}

#[derive(serde::Deserialize)]
struct ArborDigestRecord {
    source_path: Option<String>,
    digest_file: Option<String>,
}

fn read_course_units_override(root: &Path, course: &str) -> HashMap<String, String> {
    let path = root.join(".arbor").join("courses.json");
    let Ok(text) = std::fs::read_to_string(&path) else {
        return HashMap::new();
    };
    let Ok(doc) = serde_json::from_str::<serde_json::Value>(&text) else {
        return HashMap::new();
    };
    let Some(courses) = doc.get("courses").and_then(|c| c.as_object()) else {
        return HashMap::new();
    };
    let Some(entry) = courses.get(course).and_then(|e| e.as_object()) else {
        return HashMap::new();
    };
    let Some(units) = entry.get("units").and_then(|u| u.as_object()) else {
        return HashMap::new();
    };
    let mut out = HashMap::new();
    for (key, value) in units {
        if let Some(v) = value.as_str() {
            if !v.is_empty() {
                out.insert(key.clone(), v.to_string());
            }
        }
    }
    out
}

fn load_arbor_course_manifest(course_dir: &Path) -> Option<ArborCourseManifest> {
    let path = course_dir.join("arbor-course.json");
    let text = std::fs::read_to_string(&path).ok()?;
    serde_json::from_str(&text).ok()
}

fn record_for_digest<'a>(
    manifest: &'a ArborCourseManifest,
    digest_rel: &str,
) -> Option<&'a ArborDigestRecord> {
    manifest.records.as_ref()?.iter().find(|rec| {
        rec.digest_file
            .as_deref()
            .map(|df| df == digest_rel)
            .unwrap_or(false)
    })
}

fn unit_from_source_path(course: &str, source_path: &str) -> Option<String> {
    let prefix = format!("{course}/");
    let rest = source_path.strip_prefix(&prefix)?;
    let mut parts = rest.split('/');
    let first = parts.next()?;
    if parts.next().is_some() {
        Some(first.to_string())
    } else {
        None
    }
}

fn digest_unit_and_source(
    course: &str,
    digest_rel: &str,
    manifest: Option<&ArborCourseManifest>,
    units_override: &HashMap<String, String>,
) -> (Option<String>, Option<String>) {
    if let Some(unit) = units_override.get(digest_rel) {
        let source = manifest
            .and_then(|m| record_for_digest(m, digest_rel))
            .and_then(|r| r.source_path.clone());
        return (Some(unit.clone()), source);
    }
    let Some(m) = manifest else {
        return (None, None);
    };
    let Some(rec) = record_for_digest(m, digest_rel) else {
        return (None, None);
    };
    let source_path = rec.source_path.clone();
    let unit = source_path
        .as_deref()
        .and_then(|sp| unit_from_source_path(course, sp));
    (unit, source_path)
}

fn validate_import_subfolder(subfolder: &str) -> Result<(), String> {
    validate_path_component(subfolder, "subfolder")?;
    if subfolder.starts_with('.') {
        return Err("Invalid subfolder".into());
    }
    if is_reserved_course_name(subfolder) {
        return Err(format!(
            "\"{subfolder}\" is reserved. Choose a different folder name."
        ));
    }
    Ok(())
}

fn markdown_title(text: &str) -> Option<String> {
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with("<!--") {
            continue;
        }
        return trimmed
            .strip_prefix("# ")
            .map(str::trim)
            .filter(|title| !title.is_empty())
            .map(str::to_string);
    }
    None
}

/// Folders Arbor owns inside a knowledge root. Listing and watching skip only these,
/// so a class folder that predates the newer reserved names stays visible.
pub(crate) fn is_internal_folder_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower == "_arbor_cache"
        || lower == "study"
        || lower == "digests"
        || name.starts_with('.')
}

/// Names new classes and import subfolders may not take: the internal folders plus the
/// Local and Chat scopes. Existing folders with these names are still listed and watched.
pub(crate) fn is_reserved_course_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    is_internal_folder_name(name) || lower == "local" || lower == "chat"
}

fn is_course_dir_name(name: &str) -> bool {
    !name.is_empty() && !is_internal_folder_name(name)
}

fn date_from_stem(stem: &str) -> String {
    if let Some((day, clock)) = stem.split_once('T') {
        if clock.len() >= 4 && clock[..4].chars().all(|c| c.is_ascii_digit()) {
            let hh = &clock[..2];
            let mm = &clock[2..4];
            return format!("{day} · {hh}:{mm}");
        }
    }
    stem.to_string()
}

#[tauri::command]
pub async fn list_courses(root: String) -> Result<Vec<String>, String> {
    spawn_blocking_cmd(move || {
        let root_path = Path::new(&root);
        if !root_path.is_dir() {
            return Err(format!("Not a folder: {root}"));
        }
        let mut courses = Vec::new();
        for entry in std::fs::read_dir(root_path).map_err(|e| e.to_string())? {
            let entry = entry.map_err(|e| e.to_string())?;
            if !entry.file_type().map_err(|e| e.to_string())?.is_dir() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            if !is_course_dir_name(&name) {
                continue;
            }
            courses.push(name);
        }
        courses.sort_by(|a, b| a.to_lowercase().cmp(&b.to_lowercase()));
        Ok(courses)
    })
    .await
}

const SOURCE_EXTENSIONS: &[&str] = &["pdf", "pptx", "docx"];

/// `<stem>-2.<ext>`, `-3`, ... the first name that is free on disk and not in `taken`
/// (lowercased names, so a clash is judged as the manifest judges it, D16).
fn unique_dest(dir: &Path, file_name: &std::ffi::OsStr, taken: &HashSet<String>) -> PathBuf {
    let path = Path::new(file_name);
    let stem = path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".into());
    let ext = path.extension().map(|s| s.to_string_lossy().into_owned());
    let mut n = 2u32;
    loop {
        let name = match &ext {
            Some(ext) => format!("{stem}-{n}.{ext}"),
            None => format!("{stem}-{n}"),
        };
        let candidate = dir.join(&name);
        if !taken.contains(&name.to_lowercase()) && !candidate.exists() {
            return candidate;
        }
        n += 1;
    }
}

fn path_is_under(path: &Path, dir: &Path) -> bool {
    match (path.canonicalize(), dir.canonicalize()) {
        (Ok(path), Ok(dir)) => path.starts_with(dir),
        _ => false,
    }
}

fn dest_file_name(path: &Path) -> Result<String, String> {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .filter(|n| !n.is_empty())
        .ok_or_else(|| format!("Invalid path: {}", path.display()))
}

#[tauri::command]
pub async fn create_course(root: String, name: String) -> Result<String, String> {
    spawn_blocking_cmd(move || {
        let name = name.trim();
        if name.is_empty() {
            return Err("Class name cannot be empty".into());
        }
        validate_path_component(name, "course name")?;
        if is_reserved_course_name(name) {
            return Err(format!(
                "\"{name}\" is reserved. Choose a different class name."
            ));
        }
        let path = Path::new(&root).join(name);
        if path.exists() {
            return Err(format!("A class named {name} already exists"));
        }
        std::fs::create_dir(&path).map_err(|e| e.to_string())?;
        Ok(name.to_string())
    })
    .await
}

/// What `import_sources` needs from the running app, passed in so a test needs no
/// `AppHandle`.
pub(crate) struct ImportEnv<'a> {
    /// The library's worker runs over SSH: `choices` is ignored and the import copies as it
    /// always did (D23).
    pub remote: bool,
    /// A job runs or waits in this class (D3).
    pub class_busy: &'a dyn Fn() -> bool,
    /// How long to wait for the repo lock before giving up.
    pub repo_lock_timeout: std::time::Duration,
    /// How long to wait for the flags lock before giving up (the file's protocol says 5 s).
    pub flags_lock_timeout: std::time::Duration,
}

/// A sync can hold the repo lock for as long as a fetch takes: wait a while for it, then say
/// so, rather than leave an import hanging behind a stuck one.
const REPO_LOCK_WAIT: std::time::Duration = std::time::Duration::from_secs(30);

const JOB_RUNNING_IN_CLASS: &str = "A job is running in this class. Try again when it finishes.";

/// Import files into a class (RFC I6).
///
/// `choices` maps a picked path to what to do when its name matches a source already in the
/// class: `update | rebuild | keep_both | replace | skip`. With no choice a clashing file is
/// kept as a second file and nothing is overwritten. Returns the stored file names, as before.
///
/// Only `update`, `rebuild` and `replace` write onto a stored file, and they do it through a
/// temp file renamed over it. Every other copy creates its destination exclusively and, when
/// the name has been taken since the scan, lands under the next free one.
///
/// An import that fails partway stops with an error and takes back the files it created and
/// their flags, so trying again can't store a file twice (C75). A stored file that an
/// `update`, `rebuild` or `replace` already wrote over stays written: its old bytes are gone,
/// and the same pick written again changes nothing more.
#[tauri::command]
pub async fn import_sources(
    app: tauri::AppHandle,
    root: String,
    course: String,
    paths: Vec<String>,
    subfolder: Option<String>,
    choices: Option<HashMap<String, String>>,
) -> Result<Vec<String>, String> {
    spawn_blocking_cmd(move || {
        let remote = root_is_remote(&app, &root);
        let busy = || {
            app.state::<JobHub>()
                .read(|scheduler| scheduler.is_active_for(&root, Some(&course)))
        };
        let env = ImportEnv {
            remote,
            class_busy: &busy,
            repo_lock_timeout: REPO_LOCK_WAIT,
            flags_lock_timeout: source_flags::LOCK_TIMEOUT,
        };
        import_sources_in(
            &root,
            &course,
            paths,
            subfolder.as_deref(),
            &choices.unwrap_or_default(),
            &env,
        )
    })
    .await
}

/// Whether the library's saved worker runs over SSH. A dangling worker id counts as local:
/// import has never needed the worker, and the files are on this machine either way.
fn root_is_remote(app: &tauri::AppHandle, root: &str) -> bool {
    matches!(
        settings::transport_for_root(&settings::load(app), root),
        Ok(WorkerTransport::Ssh { .. })
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ImportChoice {
    Update,
    Rebuild,
    KeepBoth,
    Replace,
    Skip,
}

fn parse_import_choice(value: &str) -> Result<ImportChoice, String> {
    match value {
        "update" => Ok(ImportChoice::Update),
        "rebuild" => Ok(ImportChoice::Rebuild),
        "keep_both" => Ok(ImportChoice::KeepBoth),
        "replace" => Ok(ImportChoice::Replace),
        "skip" => Ok(ImportChoice::Skip),
        other => Err(format!("Invalid choice: {other}")),
    }
}

/// The flag an import sets on a source, with the source's path relative to the library root.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FlagChange {
    Rebuild,
    ReplacePending,
}

impl FlagChange {
    fn apply(self, flags: &mut source_flags::SourceFlags) {
        match self {
            FlagChange::Rebuild => flags.rebuild = true,
            FlagChange::ReplacePending => flags.replace_pending = true,
        }
    }
}

/// What the import reads from `arbor-course.json` (D16, Q26, Q35, Q49): the sources, each with
/// its latest stored hash, and the digest files their records name. Everything else in the
/// manifest, the added `lectures` map included, is ignored. A manifest that can't be read
/// counts as no manifest, as for `list_digests`.
#[derive(Default)]
struct ImportManifest {
    /// Every source the manifest knows, a `sources` key or a record's `source_path`, whether
    /// or not its file is still on disk. The value is the source's latest hash: its `sources`
    /// entry's, else, for a manifest from before those entries, its latest record's (Q58).
    sources: std::collections::BTreeMap<String, Option<String>>,
    digests: HashMap<String, Vec<String>>,
}

impl ImportManifest {
    fn read(course_dir: &Path) -> Self {
        let mut manifest = ImportManifest::default();
        let Ok(text) = std::fs::read_to_string(course_dir.join("arbor-course.json")) else {
            return manifest;
        };
        let Ok(doc) = serde_json::from_str::<serde_json::Value>(&text) else {
            return manifest;
        };
        let mut record_hash: HashMap<String, String> = HashMap::new();
        for record in doc
            .get("records")
            .and_then(|r| r.as_array())
            .into_iter()
            .flatten()
        {
            let Some(source) = record.get("source_path").and_then(|v| v.as_str()) else {
                continue;
            };
            manifest.sources.entry(source.to_string()).or_insert(None);
            if let Some(hash) = record.get("source_hash").and_then(|v| v.as_str()) {
                record_hash.insert(source.to_string(), hash.to_string());
            }
            if let Some(digest) = record.get("digest_file").and_then(|v| v.as_str()) {
                manifest
                    .digests
                    .entry(source.to_string())
                    .or_default()
                    .push(digest.to_string());
            }
        }
        for (key, entry) in doc
            .get("sources")
            .and_then(|s| s.as_object())
            .into_iter()
            .flatten()
        {
            let hash = entry
                .get("source_hash")
                .and_then(|v| v.as_str())
                .map(str::to_string);
            manifest.sources.insert(key.clone(), hash);
        }
        for (source, hash) in manifest.sources.iter_mut() {
            if hash.is_none() {
                *hash = record_hash.get(source).cloned();
            }
        }
        manifest
    }

    /// A source has a lecture while one of its records' digest files is still there (C32).
    fn has_lecture(&self, course_dir: &Path, source: &str) -> bool {
        self.digests
            .get(source)
            .is_some_and(|files| files.iter().any(|file| course_dir.join(file).is_file()))
    }
}

/// The source a picked name clashes with (D16).
struct Clash {
    /// Its path relative to the library root, spelled as stored: where Update, Rebuild and
    /// Replace write, and the key of its flags.
    stored_rel: String,
    /// Its latest stored hash, when the manifest has the source.
    hash: Option<String>,
    has_lecture: bool,
}

fn parent_of(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(parent, _)| parent)
}

fn name_of(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// What the import knows about the import folder before it copies anything.
struct ImportScan {
    /// The folder as the manifest spells it: `Biology` or `Biology/Unit 2`.
    folder: String,
    course_dir: PathBuf,
    manifest: ImportManifest,
    /// The names of the regular files in the folder, a link to one included. Only these can
    /// clash on disk, as in the worker's `_on_disk`: a folder named `x.pdf` is not a source.
    disk_files: Vec<String>,
    /// Lowercased names a new file can't take: anything on disk (a folder too, which a file
    /// can't be written over), in the manifest, or given to an earlier file of this batch.
    taken: HashSet<String>,
    /// Lowercased names this batch writes to, or leaves where they are (a picked file that
    /// is already in the folder).
    written: HashSet<String>,
}

impl ImportScan {
    fn new(course_dir: &Path, course: &str, subfolder: Option<&str>, dest_dir: &Path) -> Self {
        let folder = match subfolder {
            Some(sub) => format!("{course}/{sub}"),
            None => course.to_string(),
        };
        let manifest = ImportManifest::read(course_dir);
        let mut on_disk: Vec<(String, PathBuf)> = std::fs::read_dir(dest_dir)
            .map(|entries| {
                entries
                    .filter_map(Result::ok)
                    .map(|entry| (entry.file_name().to_string_lossy().into_owned(), entry.path()))
                    .collect()
            })
            .unwrap_or_default();
        let mut taken: HashSet<String> = on_disk.iter().map(|(n, _)| n.to_lowercase()).collect();
        // `metadata` follows links, as the worker's `is_file()` does.
        on_disk.retain(|(_, path)| std::fs::metadata(path).is_ok_and(|m| m.is_file()));
        let disk_files = on_disk.into_iter().map(|(name, _)| name).collect();
        taken.extend(
            manifest
                .sources
                .keys()
                .filter(|key| parent_of(key) == folder)
                .map(|key| name_of(key).to_lowercase()),
        );
        ImportScan {
            folder,
            course_dir: course_dir.to_path_buf(),
            manifest,
            disk_files,
            taken,
            written: HashSet::new(),
        }
    }

    /// The source in this folder with this name, compared lowercased: one in the manifest,
    /// else a file on disk that has no manifest entry (D16, D21). Where several match, the
    /// one spelled as the picked name, else the first.
    fn find_clash(&self, name: &str) -> Option<Clash> {
        let key = name.to_lowercase();
        let exact = format!("{}/{name}", self.folder);
        let stored: Vec<&String> = self
            .manifest
            .sources
            .keys()
            .filter(|path| parent_of(path) == self.folder && name_of(path).to_lowercase() == key)
            .collect();
        if !stored.is_empty() {
            let source = stored
                .iter()
                .find(|path| ***path == exact)
                .unwrap_or(&stored[0]);
            return Some(Clash {
                stored_rel: (*source).clone(),
                hash: self.manifest.sources[*source].clone(),
                has_lecture: self.manifest.has_lecture(&self.course_dir, source),
            });
        }
        let mut on_disk: Vec<&String> = self
            .disk_files
            .iter()
            .filter(|disk| disk.to_lowercase() == key)
            .collect();
        on_disk.sort();
        let found = on_disk
            .iter()
            .find(|disk| ***disk == name)
            .or_else(|| on_disk.first())?;
        Some(Clash {
            stored_rel: format!("{}/{found}", self.folder),
            hash: None,
            has_lecture: false,
        })
    }
}

enum CopyKind {
    /// A new file, or a second file kept beside a clashing one. It is created exclusively, so
    /// it never replaces anything: a name taken by the time of the copy sends it to the next
    /// free one (and `auto_name` is set on whatever name it lands under).
    Create { auto_name: bool },
    /// Update, Rebuild and Replace: the one copy that writes onto a stored source. Its flag,
    /// a path relative to the library root, is set before the copy and taken back if it fails.
    Overwrite { flag: Option<(String, FlagChange)> },
}

struct CopyStep {
    src: PathBuf,
    /// Where the plan puts it; a `Create` that finds the name taken lands elsewhere.
    dest: PathBuf,
    kind: CopyKind,
}

impl CopyStep {
    /// The file clashed with a source: its copy and flag happen under the repo lock.
    fn clashes(&self) -> bool {
        matches!(
            self.kind,
            CopyKind::Create { auto_name: true } | CopyKind::Overwrite { .. }
        )
    }

    /// The copy writes over a stored source, so it can't run while a job works in the class.
    fn overwrites(&self) -> bool {
        matches!(self.kind, CopyKind::Overwrite { .. })
    }

    /// The copy comes with a flag write, so the flags file has to be one Arbor can change.
    fn sets_a_flag(&self) -> bool {
        matches!(
            self.kind,
            CopyKind::Create { auto_name: true } | CopyKind::Overwrite { flag: Some(_) }
        )
    }
}

/// A file this import created, kept so a failure later in the batch can take it back.
struct CreatedCopy {
    path: PathBuf,
    /// Its source path relative to the root and the flags it had before this import set
    /// `auto_name` on it, once that was done.
    flagged: Option<(String, source_flags::SourceFlags)>,
}

/// Take back what a failed import made, so a retry finds the library as it was: the files it
/// created (made exclusively, so they are its own to remove) and the flags it set on them.
/// A file that was stored before, or that another writer put there, is never touched, and
/// neither is a stored file an update wrote over: only the file's old bytes could undo that.
/// Best effort. The flags are put back only until one can't be, so a flags lock that stays
/// held costs one wait and not one per file.
fn take_back_copies(
    root: &str,
    created: Vec<CreatedCopy>,
    flags_lock_timeout: std::time::Duration,
) {
    let mut flagged = Vec::new();
    for copy in created.into_iter().rev() {
        let _ = std::fs::remove_file(&copy.path);
        flagged.extend(copy.flagged);
    }
    for (rel, before) in flagged {
        let put_back = source_flags::update_flags_within(
            root,
            &rel,
            |flags| *flags = before,
            flags_lock_timeout,
        );
        if put_back.is_err() {
            break;
        }
    }
}

enum ImportStep {
    /// The picked file is already in the import folder: it stays where it is.
    InPlace(String),
    Skip,
    Copy(CopyStep),
}

fn file_sha256(path: &Path) -> std::io::Result<String> {
    use std::io::Read;
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; 1 << 20];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

/// What a picked file looked like when it was read: a file with the same length and
/// modification time later has the same bytes, as far as an import can tell.
#[derive(PartialEq)]
struct FileStamp {
    len: u64,
    modified: std::time::SystemTime,
}

impl FileStamp {
    fn of(path: &Path) -> Option<FileStamp> {
        let meta = std::fs::metadata(path).ok()?;
        Some(FileStamp {
            len: meta.len(),
            modified: meta.modified().ok()?,
        })
    }
}

/// The SHA-256 of each picked file an import has read (C74). The first plan runs before the
/// repo lock and the plan under it runs again from the library as it is then; the lock holds
/// up syncs and job launches, so the second plan must not read a big file a second time. A
/// file that changed since it was read (another length or modification time) is read again.
struct PickedHashes<'a> {
    hash: &'a dyn Fn(&Path) -> std::io::Result<String>,
    known: HashMap<PathBuf, (FileStamp, String)>,
}

impl<'a> PickedHashes<'a> {
    fn new(hash: &'a dyn Fn(&Path) -> std::io::Result<String>) -> Self {
        PickedHashes {
            hash,
            known: HashMap::new(),
        }
    }

    fn of(&mut self, path: &Path) -> std::io::Result<String> {
        // The stamp is taken before the read: a file that changes while it is read then
        // differs from its stamp, and is read again.
        let stamp = FileStamp::of(path);
        if let (Some(stamp), Some((known, hash))) = (&stamp, self.known.get(path)) {
            if known == stamp {
                return Ok(hash.clone());
            }
        }
        let hash = (self.hash)(path)?;
        if let Some(stamp) = stamp {
            self.known.insert(path.to_path_buf(), (stamp, hash.clone()));
        }
        Ok(hash)
    }
}

/// Decide, before anything is copied, what happens to each picked file (D3, D16, I6).
fn plan_import(
    root: &str,
    scan: &mut ImportScan,
    dest_dir: &Path,
    paths: &[String],
    choices: &HashMap<String, ImportChoice>,
    hashes: &mut PickedHashes,
) -> Result<Vec<ImportStep>, String> {
    let mut steps = Vec::new();
    for src in paths {
        let src_path = Path::new(src);
        let file_name = src_path
            .file_name()
            .ok_or_else(|| format!("Invalid path: {src}"))?;
        let name = file_name.to_string_lossy().into_owned();
        let key = name.to_lowercase();
        // A file already inside the import folder is not a clash: it stays where it is.
        if path_is_under(src_path, dest_dir) {
            scan.written.insert(key);
            steps.push(ImportStep::InPlace(name));
            continue;
        }
        let Some(clash) = scan.find_clash(&name) else {
            // Nothing stored has this name. Two new files that share one still get `-2`.
            let dest = if scan.taken.contains(&key) {
                unique_dest(dest_dir, file_name, &scan.taken)
            } else {
                dest_dir.join(file_name)
            };
            let out_name = dest_file_name(&dest)?;
            scan.taken.insert(out_name.to_lowercase());
            scan.written.insert(out_name.to_lowercase());
            steps.push(ImportStep::Copy(CopyStep {
                src: src_path.to_path_buf(),
                dest,
                kind: CopyKind::Create { auto_name: false },
            }));
            continue;
        };
        let mut choice = choices.get(src).copied().unwrap_or(ImportChoice::KeepBoth);
        if choice == ImportChoice::Skip {
            steps.push(ImportStep::Skip);
            continue;
        }
        // The same bytes as the source's latest version: nothing to import (Q26, Q58).
        if let Some(stored_hash) = &clash.hash {
            let picked = hashes
                .of(src_path)
                .map_err(|e| format!("Couldn't read {name}: {e}"))?;
            if picked == *stored_hash {
                steps.push(ImportStep::Skip);
                continue;
            }
        }
        if !clash.has_lecture && matches!(choice, ImportChoice::Rebuild | ImportChoice::Replace) {
            choice = ImportChoice::Update; // no lecture to rebuild or reset
        }
        if choice != ImportChoice::KeepBoth && scan.written.contains(&key) {
            // An earlier file of this batch already took the stored file's name.
            choice = ImportChoice::KeepBoth;
        }
        if choice == ImportChoice::KeepBoth {
            let dest = unique_dest(dest_dir, file_name, &scan.taken);
            let out_name = dest_file_name(&dest)?;
            scan.taken.insert(out_name.to_lowercase());
            scan.written.insert(out_name.to_lowercase());
            steps.push(ImportStep::Copy(CopyStep {
                src: src_path.to_path_buf(),
                dest,
                kind: CopyKind::Create { auto_name: true },
            }));
            continue;
        }
        scan.written.insert(key);
        let flag = match choice {
            ImportChoice::Rebuild => Some((clash.stored_rel.clone(), FlagChange::Rebuild)),
            ImportChoice::Replace => Some((clash.stored_rel.clone(), FlagChange::ReplacePending)),
            _ => None,
        };
        steps.push(ImportStep::Copy(CopyStep {
            src: src_path.to_path_buf(),
            dest: Path::new(root).join(&clash.stored_rel),
            kind: CopyKind::Overwrite { flag },
        }));
    }
    Ok(steps)
}

/// Hold the library's repo lock, the flock the worker's commits and syncs share, until the
/// returned file is dropped. A library with no git directory has no lock: `None`.
fn hold_repo_lock(root: &Path, timeout: std::time::Duration) -> Result<Option<std::fs::File>, String> {
    let Some(path) = jobs::repo_lock_path(root) else {
        return Ok(None);
    };
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    let file = std::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&path)
        .map_err(|e| format!("Couldn't open the library's lock: {e}"))?;
    let deadline = Instant::now() + timeout;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(Some(file)),
            Err(std::fs::TryLockError::WouldBlock) => {
                if Instant::now() >= deadline {
                    return Err("The library is busy. Try again in a moment.".into());
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            Err(std::fs::TryLockError::Error(error)) => {
                return Err(format!("Couldn't lock the library: {error}"));
            }
        }
    }
}

/// The repo lock, taken the first time it is needed and held until this drops. An import that
/// clashes with a stored source takes it up front; one that only adds new files takes it only
/// if a name turns out to be taken at copy time, so a plain import never waits for a sync.
struct RepoLockHold<'a> {
    root: &'a Path,
    timeout: std::time::Duration,
    /// `Some(None)`: taken, but the library has no git directory, so there is no lock to hold.
    held: Option<Option<std::fs::File>>,
}

impl<'a> RepoLockHold<'a> {
    fn new(root: &'a Path, timeout: std::time::Duration) -> Self {
        RepoLockHold {
            root,
            timeout,
            held: None,
        }
    }

    fn take(&mut self) -> Result<(), String> {
        if self.held.is_none() {
            self.held = Some(hold_repo_lock(self.root, self.timeout)?);
        }
        Ok(())
    }
}

/// Copy `src` to `dest`, which must not exist: it is created exclusively (`O_EXCL`), so a file
/// already there, or one a sync or a cloud client puts there meanwhile, is never written over.
/// Whatever was half written when the copy fails is removed, and it is ours to remove: this
/// call made it. The error is `AlreadyExists` when the name is taken.
fn copy_new(src: &Path, dest: &Path) -> std::io::Result<()> {
    let mut input = std::fs::File::open(src)?;
    let mut output = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(dest)?;
    // `std::fs::copy` gives the copy the source's permissions; so does this.
    let copied = std::io::copy(&mut input, &mut output)
        .and_then(|_| output.set_permissions(input.metadata()?.permissions()));
    if let Err(error) = copied {
        drop(output);
        let _ = std::fs::remove_file(dest);
        return Err(error);
    }
    Ok(())
}

/// Copy `src` to `dest`, or, when that name is taken by the time of the copy, to the next
/// free `-2`, `-3`, ... as a file kept beside another is named (D19). Returns where the file
/// landed and whether that is not `dest`. `on_taken` runs the first time a name is found
/// taken, before the next one is made: a file that has to be renamed is written under the
/// repo lock, and the caller takes it there.
fn copy_to_free_name(
    src: &Path,
    dest: PathBuf,
    taken: &mut HashSet<String>,
    on_taken: &mut dyn FnMut() -> Result<(), String>,
) -> Result<(PathBuf, bool), String> {
    let file_name = src
        .file_name()
        .ok_or_else(|| format!("Invalid path: {}", src.display()))?;
    let dir = dest.parent().map(Path::to_path_buf).unwrap_or_default();
    let mut dest = dest;
    let mut moved = false;
    loop {
        match copy_new(src, &dest) {
            Ok(()) => return Ok((dest, moved)),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                on_taken()?;
                taken.insert(dest_file_name(&dest)?.to_lowercase());
                dest = unique_dest(&dir, file_name, taken);
                moved = true;
            }
            Err(error) => {
                return Err(format!(
                    "Couldn't copy {}: {error}",
                    file_name.to_string_lossy()
                ));
            }
        }
    }
}

/// How many bytes of the stored file's name its temp file's name keeps (see
/// `overwrite_via_temp`): 1 for the dot, 11 for `.arbor-tmp-`, at most 10 + 1 + 32 + 1 + 20
/// for the rest, so the whole name is at most 176 bytes.
const TEMP_NAME_PART_MAX: usize = 100;

/// The first `max` bytes of `text`, or fewer when `max` falls inside a character.
fn truncate_on_char_boundary(text: &str, max: usize) -> &str {
    let mut end = max.min(text.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// Put a file at `dest` by writing a temp file beside it and renaming that over `dest`, so a
/// copy that fails partway leaves the old `dest` whole and no temp behind. `fill` writes the
/// temp file, which does not exist yet.
fn overwrite_via_temp(
    dest: &Path,
    fill: impl FnOnce(&Path) -> std::io::Result<()>,
) -> std::io::Result<()> {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static COUNTER: AtomicUsize = AtomicUsize::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    // A hidden name that no supported extension ends, so nothing mistakes it for a source.
    // It names the file it is for, but only the first bytes of that name: a file name is at
    // most 255 bytes and a stored source can have one of 250, so the whole name plus the
    // suffix would not fit. What is left of the 255 is more than the suffix ever takes (the
    // process id is 10 digits, the nanoseconds 32 hex digits, the count 20 digits).
    let dest_name = dest.file_name().unwrap_or_default().to_string_lossy();
    let temp = dest.with_file_name(format!(
        ".{}.arbor-tmp-{}-{nanos:x}-{}",
        truncate_on_char_boundary(&dest_name, TEMP_NAME_PART_MAX),
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let result = fill(&temp).and_then(|()| std::fs::rename(&temp, dest));
    // An `AlreadyExists` means the name was not ours to begin with: leave that file alone.
    if let Err(error) = &result {
        if error.kind() != std::io::ErrorKind::AlreadyExists {
            let _ = std::fs::remove_file(&temp);
        }
    }
    result
}

pub(crate) fn import_sources_in(
    root: &str,
    course: &str,
    paths: Vec<String>,
    subfolder: Option<&str>,
    choices: &HashMap<String, String>,
    env: &ImportEnv,
) -> Result<Vec<String>, String> {
    import_sources_hashing(root, course, paths, subfolder, choices, env, &file_sha256)
}

/// `import_sources_in` with the hash of a picked file taken by `hash`, so a test can count
/// the reads of the picked files.
fn import_sources_hashing(
    root: &str,
    course: &str,
    paths: Vec<String>,
    subfolder: Option<&str>,
    choices: &HashMap<String, String>,
    env: &ImportEnv,
    hash: &dyn Fn(&Path) -> std::io::Result<String>,
) -> Result<Vec<String>, String> {
    validate_path_component(course, "course name")?;
    let course_dir = Path::new(root).join(course);
    if !course_dir.is_dir() {
        return Err(format!("Class not found: {course}"));
    }
    if let Some(sub) = subfolder {
        validate_import_subfolder(sub)?;
    }
    let mut dest_dir = course_dir.clone();
    if let Some(sub) = subfolder {
        dest_dir = dest_dir.join(sub);
    }
    for src in &paths {
        let src_path = Path::new(src);
        if !src_path.is_file() {
            return Err(format!("File not found: {src}"));
        }
        let ext = src_path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        if !SOURCE_EXTENSIONS.contains(&ext.as_str()) {
            return Err(format!("Unsupported file type: {src}"));
        }
    }
    if env.remote {
        // D23: a remote worker never sees the flags or the part notes, so there are no
        // choices: the import is the one it always was.
        if subfolder.is_some() && !dest_dir.is_dir() {
            std::fs::create_dir_all(&dest_dir).map_err(|e| e.to_string())?;
        }
        return import_overwriting(&dest_dir, paths);
    }
    // A key that is not a picked path is ignored; a value that is not a choice is an error,
    // and no file has been copied yet (Q34).
    let mut parsed: HashMap<String, ImportChoice> = HashMap::new();
    for src in &paths {
        if let Some(value) = choices.get(src) {
            parsed.insert(src.clone(), parse_import_choice(value)?);
        }
    }

    let mut hashes = PickedHashes::new(hash);
    let mut scan = ImportScan::new(&course_dir, course, subfolder, &dest_dir);
    let mut steps = plan_import(root, &mut scan, &dest_dir, &paths, &parsed, &mut hashes)?;

    // The copy and the flag write that goes with it run under the repo lock, so a job that
    // starts meanwhile starts after both (jobs::launch_ticket waits on the same lock), and the
    // class is checked for a running job under it (D3).
    let mut repo_lock = RepoLockHold::new(Path::new(root), env.repo_lock_timeout);
    if steps
        .iter()
        .any(|step| matches!(step, ImportStep::Copy(copy) if copy.clashes()))
    {
        repo_lock.take()?;
        // The wait for the lock can be as long as a sync (up to the timeout), and the sync
        // may pull a new manifest or files. What decides an overwrite, a flag or the busy
        // refusal is the library as it is now that nothing else writes it: plan again (C64).
        // The plan above only found out that the lock is needed. A picked file's hash is not
        // read again unless the file changed meanwhile (C74).
        scan = ImportScan::new(&course_dir, course, subfolder, &dest_dir);
        steps = plan_import(root, &mut scan, &dest_dir, &paths, &parsed, &mut hashes)?;
    }
    if steps
        .iter()
        .any(|step| matches!(step, ImportStep::Copy(copy) if copy.overwrites()))
        && (env.class_busy)()
    {
        return Err(JOB_RUNNING_IN_CLASS.into());
    }
    // A flags file Arbor won't change fails the import at its first flag write: say so before
    // anything is copied (C75).
    if steps
        .iter()
        .any(|step| matches!(step, ImportStep::Copy(copy) if copy.sets_a_flag()))
    {
        source_flags::ensure_readable(root)?;
    }
    if steps.iter().any(|step| matches!(step, ImportStep::Copy(_))) && !dest_dir.is_dir() {
        std::fs::create_dir_all(&dest_dir).map_err(|e| e.to_string())?;
    }

    // A failure partway (a flags lock that stays held, a repo lock that does, a copy that
    // fails) leaves no new file behind. The repo lock is still held while they are taken back.
    let mut created = Vec::new();
    let result = run_import_steps(root, steps, &mut scan, &mut repo_lock, env, &mut created);
    if result.is_err() {
        take_back_copies(root, created, env.flags_lock_timeout);
    }
    result
}

/// Do what the plan says, in order, noting each file it creates in `created`.
fn run_import_steps(
    root: &str,
    steps: Vec<ImportStep>,
    scan: &mut ImportScan,
    repo_lock: &mut RepoLockHold,
    env: &ImportEnv,
    created: &mut Vec<CreatedCopy>,
) -> Result<Vec<String>, String> {
    let flags = |rel: &str, change: FlagChange| {
        source_flags::update_flags_within(
            root,
            rel,
            |flags| change.apply(flags),
            env.flags_lock_timeout,
        )
    };
    let mut imported = Vec::new();
    for step in steps {
        match step {
            ImportStep::InPlace(name) => imported.push(name),
            ImportStep::Skip => {}
            ImportStep::Copy(copy) => match copy.kind {
                CopyKind::Create { auto_name } => {
                    // Nothing here replaces a file: a name taken since the scan (a file that
                    // landed meanwhile, a name the filesystem folds onto another) gives the
                    // file the next free one, flagged like a file kept beside another.
                    let (dest, moved) = copy_to_free_name(
                        &copy.src,
                        copy.dest,
                        &mut scan.taken,
                        &mut || repo_lock.take(),
                    )?;
                    let made = created.len();
                    created.push(CreatedCopy {
                        path: dest.clone(),
                        flagged: None,
                    });
                    let out_name = dest_file_name(&dest)?;
                    let rel = format!("{}/{out_name}", scan.folder);
                    // The copy made a new file, so flags already kept for its path belong to
                    // a file that is gone (a kept copy deleted before it was digested, or one
                    // a failed import took back without its flag): the new file gets exactly
                    // the flags this import means, and a file that didn't clash keeps the name
                    // the user gave it (C78). Only a leftover entry costs a lock and a write.
                    let wanted = source_flags::SourceFlags {
                        auto_name: auto_name || moved,
                        ..Default::default()
                    };
                    if wanted.auto_name || source_flags::read_flags(root, &rel) != wanted {
                        repo_lock.take()?;
                        let before = source_flags::update_flags_within(
                            root,
                            &rel,
                            |flags| *flags = wanted,
                            env.flags_lock_timeout,
                        )?;
                        created[made].flagged = Some((rel, before));
                    }
                    imported.push(out_name);
                }
                CopyKind::Overwrite { flag } => {
                    let out_name = dest_file_name(&copy.dest)?;
                    // The flag goes first, so a failed flag write leaves the stored file as
                    // it was; a failed copy takes it back.
                    let before = match &flag {
                        Some((rel, change)) => Some(flags(rel, *change)?),
                        None => None,
                    };
                    let copied = overwrite_via_temp(&copy.dest, |temp| copy_new(&copy.src, temp));
                    if let Err(error) = copied {
                        if let (Some((rel, _)), Some(before)) = (&flag, before) {
                            let _ = source_flags::update_flags_within(
                                root,
                                rel,
                                |flags| *flags = before,
                                env.flags_lock_timeout,
                            );
                        }
                        return Err(format!("Couldn't copy {out_name}: {error}"));
                    }
                    imported.push(out_name);
                }
            },
        }
    }
    Ok(imported)
}

/// The import as it was before choices: a file takes its own name and replaces whatever has
/// it, and a name used twice in one batch gets `-2`. Used with an SSH worker (D23).
fn import_overwriting(dest_dir: &Path, paths: Vec<String>) -> Result<Vec<String>, String> {
    let mut imported = Vec::new();
    let mut used_names: HashSet<String> = HashSet::new();
    for src in paths {
        let src_path = Path::new(&src);
        let file_name = src_path
            .file_name()
            .ok_or_else(|| format!("Invalid path: {src}"))?;
        let name_key = file_name.to_string_lossy().to_ascii_lowercase();
        if path_is_under(src_path, dest_dir) {
            imported.push(file_name.to_string_lossy().into_owned());
            used_names.insert(name_key);
            continue;
        }
        let dest = if used_names.contains(&name_key) {
            unique_dest(dest_dir, file_name, &HashSet::new())
        } else {
            dest_dir.join(file_name)
        };
        std::fs::copy(src_path, &dest).map_err(|e| e.to_string())?;
        let out_name = dest_file_name(&dest)?;
        used_names.insert(name_key);
        imported.push(out_name);
    }
    Ok(imported)
}

/// Per-source flags kept on this machine (RFC I1, Q57, Q70).
///
/// The file, its format and its lock protocol are the worker's `source_flags.py`, which
/// writes it too: `<root>/.arbor/users/<user>/local/source-flags.json`, a JSON object keyed by
/// the source's path relative to the library root. A writer takes `source-flags.lock` (flock,
/// retried every 20 ms for up to 5 s), re-reads the file, changes one entry and writes the
/// file back by renaming a temp file over it. A reader takes no lock.
pub(crate) mod source_flags {
    use serde_json::{Map, Value};
    use std::path::{Path, PathBuf};
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    pub const LOCK_TIMEOUT: Duration = Duration::from_secs(5);
    const LOCK_POLL: Duration = Duration::from_millis(20);
    const FLAGS_FILENAME: &str = "source-flags.json";
    const LOCK_FILENAME: &str = "source-flags.lock";
    const LOCK_FAILED_MESSAGE: &str = "Couldn't update the library's flags. Try again.";
    /// The line the worker keeps in `.git/info/exclude` so the flags never sync.
    const LOCAL_STATE_GIT_EXCLUDE: &str = ".arbor/users/*/local/";

    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct SourceFlags {
        /// Rename this source after its lecture's title once the library is idle.
        pub auto_name: bool,
        /// Digest the whole file again into the lecture's existing digest file.
        pub rebuild: bool,
        /// Replace was confirmed and the file copied, but the lecture is not reset yet.
        pub replace_pending: bool,
    }

    impl SourceFlags {
        fn from_value(value: Option<&Value>) -> Self {
            let flag = |name: &str| {
                value
                    .and_then(|v| v.get(name))
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
            };
            SourceFlags {
                auto_name: flag("auto_name"),
                rebuild: flag("rebuild"),
                replace_pending: flag("replace_pending"),
            }
        }

        /// The entry as written, or `None` when every flag is false: such an entry is removed.
        fn to_value(self) -> Option<Value> {
            if !(self.auto_name || self.rebuild || self.replace_pending) {
                return None;
            }
            Some(serde_json::json!({
                "auto_name": self.auto_name,
                "rebuild": self.rebuild,
                "replace_pending": self.replace_pending,
            }))
        }
    }

    pub fn flags_path(root: &str) -> Result<PathBuf, String> {
        Ok(Path::new(root)
            .join(".arbor")
            .join("users")
            .join(super::git_user_dirname(root)?)
            .join("local")
            .join(FLAGS_FILENAME))
    }

    /// The file's JSON object. A missing file reads as `{}`; one that is not a JSON object
    /// is an error, because writing only our key would delete every other entry.
    fn read_object(path: &Path) -> Result<Map<String, Value>, ()> {
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Map::new()),
            Err(_) => return Err(()),
        };
        match serde_json::from_str::<Value>(&text) {
            Ok(Value::Object(map)) => Ok(map),
            _ => Err(()),
        }
    }

    fn damaged_message(path: &Path) -> String {
        format!(
            "The library's flags file {} is damaged, so Arbor won't change it. \
             Fix or delete it, then try again.",
            path.display()
        )
    }

    /// Whether Arbor can change the flags file: a missing file can, one that is not a JSON
    /// object can't. A writer finds that out at its first write, so an import asks first.
    pub fn ensure_readable(root: &str) -> Result<(), String> {
        let path = flags_path(root)?;
        read_object(&path)
            .map(|_| ())
            .map_err(|()| damaged_message(&path))
    }

    /// A source's flags. A reader takes no lock, and treats an unreadable file as empty.
    pub fn read_flags(root: &str, source_path: &str) -> SourceFlags {
        let Ok(path) = flags_path(root) else {
            return SourceFlags::default();
        };
        let data = read_object(&path).unwrap_or_default();
        SourceFlags::from_value(data.get(source_path))
    }

    /// Change one source's flags in one locked read-modify-write and return what they were
    /// before, so a caller can put them back. Nothing is written when nothing changes.
    pub fn update_flags_within(
        root: &str,
        source_path: &str,
        change: impl FnOnce(&mut SourceFlags),
        timeout: Duration,
    ) -> Result<SourceFlags, String> {
        let path = flags_path(root)?;
        let dir = path
            .parent()
            .ok_or_else(|| "Invalid flags path".to_string())?;
        if !dir.exists() {
            std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
            ensure_local_state_excluded(Path::new(root));
        }
        let _lock = lock_exclusive(&dir.join(LOCK_FILENAME), timeout)?;
        let mut data = read_object(&path).map_err(|()| damaged_message(&path))?;
        let before = data.get(source_path).cloned();
        let before_flags = SourceFlags::from_value(before.as_ref());
        let mut flags = before_flags;
        change(&mut flags);
        match flags.to_value() {
            Some(entry) => {
                data.insert(source_path.to_string(), entry);
            }
            None => {
                data.remove(source_path);
            }
        }
        if data.get(source_path) != before.as_ref() {
            let text = serde_json::to_string_pretty(&Value::Object(data))
                .map_err(|e| e.to_string())?;
            write_atomic(&path, &(escape_non_ascii(&text) + "\n"))?;
        }
        Ok(before_flags)
    }

    /// The text as Python's `json.dumps` (`ensure_ascii`) writes it: every character outside
    /// printable ASCII becomes `\uXXXX`, lowercase, and one above U+FFFF a surrogate pair
    /// (`\ud83d\ude00`), so both writers leave the same bytes. The JSON text has such
    /// characters only inside strings (`serde_json` escapes the quote, the backslash and the
    /// control characters already), where the escape means the same character.
    fn escape_non_ascii(json: &str) -> String {
        use std::fmt::Write;
        let mut out = String::with_capacity(json.len());
        for c in json.chars() {
            // Below `~` is printable ASCII, the pretty printer's newlines included (a control
            // character inside a string is already escaped); DEL and above are not.
            if c <= '~' {
                out.push(c);
            } else {
                let mut units = [0u16; 2];
                for unit in c.encode_utf16(&mut units) {
                    let _ = write!(out, "\\u{unit:04x}");
                }
            }
        }
        out
    }

    /// An exclusive flock on the lock file, retried until `timeout`. The kernel drops it when
    /// the file closes or the process dies, so no stale lock is left to clean up.
    fn lock_exclusive(lock_path: &Path, timeout: Duration) -> Result<std::fs::File, String> {
        let file = std::fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(lock_path)
            .map_err(|e| format!("Couldn't open {}: {e}", lock_path.display()))?;
        let deadline = Instant::now() + timeout;
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(file),
                Err(std::fs::TryLockError::WouldBlock) => {
                    if Instant::now() >= deadline {
                        return Err(LOCK_FAILED_MESSAGE.into());
                    }
                    std::thread::sleep(LOCK_POLL);
                }
                Err(std::fs::TryLockError::Error(error)) => {
                    return Err(format!("Couldn't lock {}: {error}", lock_path.display()));
                }
            }
        }
    }

    fn write_atomic(path: &Path, content: &str) -> Result<(), String> {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let tmp = path.with_file_name(format!(
            ".{FLAGS_FILENAME}.tmp-{}-{nanos:x}",
            std::process::id()
        ));
        let result = std::fs::write(&tmp, content).and_then(|()| std::fs::rename(&tmp, path));
        if result.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        result.map_err(|e| e.to_string())
    }

    /// Keep per-user local state out of git: append it to `.git/info/exclude` when missing
    /// (idempotent, best effort), as the worker's `ensure_local_state_excluded` does.
    fn ensure_local_state_excluded(root: &Path) {
        let Ok(output) = Command::new("git")
            .arg("-C")
            .arg(root)
            .args(["rev-parse", "--git-path", "info/exclude"])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .output()
        else {
            return;
        };
        if !output.status.success() {
            return;
        }
        let rel = String::from_utf8_lossy(&output.stdout).trim().to_string();
        if rel.is_empty() {
            return;
        }
        let mut exclude = PathBuf::from(rel);
        if exclude.is_relative() {
            exclude = root.join(exclude);
        }
        let result = (|| -> std::io::Result<()> {
            if let Some(dir) = exclude.parent() {
                std::fs::create_dir_all(dir)?;
            }
            let existing = match std::fs::read_to_string(&exclude) {
                Ok(text) => text,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
                Err(error) => return Err(error),
            };
            if existing.lines().any(|line| line == LOCAL_STATE_GIT_EXCLUDE) {
                return Ok(());
            }
            let mut text = existing.clone();
            if existing.lines().last().is_some_and(|line| !line.trim().is_empty()) {
                text.push('\n');
            }
            text.push_str(LOCAL_STATE_GIT_EXCLUDE);
            text.push('\n');
            std::fs::write(&exclude, text)
        })();
        let _ = result;
    }
}

/// What `classify_import` and every lecture command say with an SSH worker (D23, Q80).
pub(crate) const REMOTE_UNAVAILABLE_MESSAGE: &str = "Not available with a remote worker yet";

fn classify_import_blocked(remote: bool) -> Option<String> {
    remote.then(|| REMOTE_UNAVAILABLE_MESSAGE.to_string())
}

fn build_classify_import_argv(
    root: &str,
    course: &str,
    files_file: &str,
    subfolder: Option<&str>,
) -> Result<Vec<String>, String> {
    validate_path_component(course, "course name")?;
    let mut argv = vec!["classify-import", "--root", root, "--course", course];
    if let Some(sub) = subfolder {
        validate_import_subfolder(sub)?;
        argv.extend(["--subfolder", sub]);
    }
    argv.extend(["--files-file", files_file]);
    Ok(argv.into_iter().map(String::from).collect())
}

/// The picked paths as a JSON array in a private temp file, so a large import can't overflow
/// the worker's argument list. The file is removed when the guard drops.
fn write_files_list(paths: &[String]) -> Result<RemoveOnDrop, String> {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static COUNTER: AtomicUsize = AtomicUsize::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let path = std::env::temp_dir().join(format!(
        "arbor-classify-{}-{nanos:x}-{}.json",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&path).map_err(|e| e.to_string())?;
    let guard = RemoveOnDrop(path);
    let bytes = serde_json::to_vec(paths).map_err(|e| e.to_string())?;
    file.write_all(&bytes).map_err(|e| e.to_string())?;
    Ok(guard)
}

/// Check picked files against the class's sources by name and content (RFC I4): the worker's
/// `classify-import` says, per file, whether its name clashes and what the content check finds.
/// Reads only; the import dialog calls it before `import_sources`.
#[tauri::command]
pub async fn classify_import(
    app: tauri::AppHandle,
    root: String,
    course: String,
    paths: Vec<String>,
    subfolder: Option<String>,
) -> Result<serde_json::Value, String> {
    spawn_blocking_cmd(move || {
        if let Some(message) = classify_import_blocked(root_is_remote(&app, &root)) {
            return Err(message);
        }
        let list = write_files_list(&paths)?;
        let files_file = list.0.to_string_lossy().into_owned();
        let argv = build_classify_import_argv(&root, &course, &files_file, subfolder.as_deref())?;
        let refs: Vec<&str> = argv.iter().map(String::as_str).collect();
        run_worker_json_app(&app, &refs)
    })
    .await
}

// ---- lecture commands: Replace, New lecture, Keep progress, the auto-names (RFC I5, I8, I9) ----
//
// Replace, New lecture and the auto-names run a worker command that commits to the library and
// moves or removes files, so no digest job may run beside them. Each one registers with the job
// scheduler as a library-wide job (`JobScope::Command`) for as long as it runs: the check "no job
// runs or waits, and the library is not held" and the start of the command are one
// step under the scheduler's lock, a digest job submitted meanwhile waits behind it (Q71, Q94).
// A library held in any way is as busy as one with a job: a sync running, or a sync conflict. The
// command is refused with the same words. A sync the scheduler has begun holds no repo lock until
// its worker reaches `repo_lock`, so a command admitted beside it would find the lock free, run
// and commit first, and the sync's conflict would then hold a library the command already
// changed. The hold is looked at twice: when the command registers, and again once it has the
// repo lock (`LibraryCommand::run_after`), because a sync the app did not start (a committer's
// own sync after its commit) may have ended in a conflict while the command waited. The hub
// writes no jobs-running marker for a command: the worker's own `apply-auto-names` reads that
// marker as "a job runs" and does nothing, so the command serialises with such a sync by the
// repo lock instead. Before the worker starts, the command waits for it, as a job's launch does
// (`jobs::wait_for_repo_lock_unless`). Keep progress only edits this machine's flags file, so
// it needs no job check.

const LIBRARY_BUSY_REPLACE: &str = "A job is running in this library. Replace the lecture when it finishes.";
const LIBRARY_BUSY_NEW_LECTURE: &str = "A job is running in this library. Try again when it finishes.";

/// How long a worker command may run: Replace and New lecture commit once (and Replace
/// reindexes the class); the auto-names commit once per file.
const REPLACE_LECTURE_DEADLINE: std::time::Duration = std::time::Duration::from_secs(120);
const SPLIT_SOURCE_DEADLINE: std::time::Duration = std::time::Duration::from_secs(120);
const APPLY_AUTO_NAMES_DEADLINE: std::time::Duration = std::time::Duration::from_secs(300);

/// What `replace_lecture` returns (RFC I5): the lecture that was reset and what was removed from
/// it. The TS side reads `digest_file` (`digests/<stem>.md`) and the four counts of `removed`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ReplaceLectureResult {
    pub digest_file: String,
    pub removed: ReplaceRemoved,
}

/// What a Replace removed, as counts: the lecture's cards, its quiz questions, the concept-map
/// nodes that lost their last lecture, and the confirming user's progress entries.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ReplaceRemoved {
    pub cards: u64,
    pub questions: u64,
    pub nodes: u64,
    pub progress: u64,
}

/// One source moved to a new name, both paths relative to the library root (RFC I8, I9).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SourceMove {
    pub from: String,
    pub to: String,
}

/// What `apply_auto_names` returns (RFC I9): the sources it renamed, and one line for each
/// source it could not name. Both can be set: the moves made stay made, and the failed sources
/// keep their flag, so the next idle tries them again. `moves` is empty while a job runs.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct AutoNamesResult {
    pub moves: Vec<SourceMove>,
    pub failures: Vec<String>,
}

/// What a worker process printed and how it ended.
#[derive(Debug, Clone, PartialEq, Eq)]
struct WorkerOutput {
    stdout: String,
    stderr: String,
    /// `None` when a signal ended the process.
    code: Option<i32>,
}

/// How long `run_worker_capture` lets a reader finish after the worker has exited. Everything the
/// worker wrote is already in its pipes by then, so this only covers a reader thread that has not
/// yet drained them.
const CAPTURE_READER_GRACE: std::time::Duration = std::time::Duration::from_millis(250);

/// One of a worker's pipes, read on its own thread into a buffer the caller can take at any
/// time: a pipe that never reaches its end (a grandchild holds it open) must not take what was
/// already read with it.
struct PipeReader {
    read: std::sync::Arc<std::sync::Mutex<Vec<u8>>>,
    thread: std::thread::JoinHandle<()>,
}

impl PipeReader {
    fn start(mut pipe: impl std::io::Read + Send + 'static) -> Self {
        let read = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let kept = std::sync::Arc::clone(&read);
        let thread = std::thread::spawn(move || {
            let mut chunk = [0u8; 8192];
            loop {
                match pipe.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(n) => kept.lock().unwrap_or_else(|e| e.into_inner()).extend_from_slice(&chunk[..n]),
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                    Err(_) => break,
                }
            }
        });
        PipeReader { read, thread }
    }

    /// What has been read so far, decoded as the worker's output is everywhere else.
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.read.lock().unwrap_or_else(|e| e.into_inner())).into_owned()
    }
}

/// Wait until both readers have reached the end of their pipes, or `until`. True when they did.
fn readers_finished_by(readers: [&PipeReader; 2], until: Instant) -> bool {
    loop {
        if readers.iter().all(|reader| reader.thread.is_finished()) {
            return true;
        }
        if Instant::now() >= until {
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

/// Run a worker command to its end and keep all three of its results. `run_worker_json` keeps
/// only the JSON line, which loses the failure lines of an `apply-auto-names` that renamed some
/// files and failed on others. The process leads its own group, so a deadline also stops what
/// it started.
///
/// After the worker has exited the call waits only `CAPTURE_READER_GRACE` for the readers: a
/// grandchild that inherited the pipes (a git or ssh helper that outlives the worker) keeps them
/// open, and waiting for their end would keep the command, and the library registered for it,
/// for as long as that grandchild lives, though nothing more can come out of the worker. What was
/// read is returned and the readers are left to end on their own.
///
/// Nothing is signalled once the worker has been reaped. Its pid is free then, and a process
/// group that has taken the number since would be killed by `kill(-pid)`; the group is stopped
/// only on the deadline path, where the unreaped leader still holds the number. (Detecting the
/// exit without reaping, `waitid(WNOWAIT)`, would keep the group addressable, but its `siginfo`
/// is read differently on Linux and macOS and a leftover helper is not worth that.)
fn run_worker_capture(
    app_dir: &Path,
    sub_args: &[&str],
    extra_env: &[(&str, &str)],
    deadline: std::time::Duration,
) -> Result<WorkerOutput, String> {
    let sidecar = if std::env::var("ARBOR_WORKER_NO_SIDECAR").as_deref() == Ok("1") {
        None
    } else {
        worker::packaged_sidecar()
    };
    let argv = worker::resolve_worker_argv(
        &|key| std::env::var(key).ok(),
        &worker::default_python_dir(app_dir),
        sub_args,
        sidecar.as_deref(),
    );
    if let Some(error) = worker::uv_project_missing_error(&argv) {
        return Err(error);
    }
    let mut command = worker::worker_command(&argv[0]);
    command
        .args(&argv[1..])
        .env("PATH", worker::process_path_for_spawn())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    secrets::apply_env_pairs(&mut command, extra_env);
    let mut child = command
        .spawn()
        .map_err(|e| format!("failed to launch worker: {e}"))?;
    let stdout = child.stdout.take().ok_or("worker stdout unavailable")?;
    let stderr = child.stderr.take().ok_or("worker stderr unavailable")?;
    let read_stdout = PipeReader::start(stdout);
    let read_stderr = PipeReader::start(stderr);
    let deadline_at = Instant::now() + deadline;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() >= deadline_at => {
                worker::kill_worker_tree(&mut child);
                let _ = child.wait();
                // The readers end on EOF by themselves; a surviving grandchild could hold the
                // pipes open, so they are not joined.
                let sub0 = sub_args.first().copied().unwrap_or("");
                return Err(format!("worker timed out after {}s: {sub0}", deadline.as_secs()));
            }
            Ok(None) => std::thread::sleep(std::time::Duration::from_millis(10)),
            Err(error) => return Err(format!("failed waiting on worker: {error}")),
        }
    };
    // The worker is gone and reaped. A pipe someone else still holds is not waited for, and no
    // signal goes to a group whose leader's pid is free (see the doc above).
    readers_finished_by([&read_stdout, &read_stderr], Instant::now() + CAPTURE_READER_GRACE);
    Ok(WorkerOutput {
        stdout: read_stdout.text(),
        stderr: read_stderr.text(),
        code: status.code(),
    })
}

/// The non-empty lines the worker wrote to stderr.
fn stderr_lines(stderr: &str) -> Vec<String> {
    stderr
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .collect()
}

/// What a lecture command says when its worker did not succeed. A refusal is exit 1 with one
/// line on stderr and that line is the message; any other end names the exit code.
fn worker_failure_message(output: &WorkerOutput) -> String {
    let lines = stderr_lines(&output.stderr);
    match (output.code, lines.last()) {
        (Some(1), Some(line)) => line.clone(),
        (Some(code), Some(line)) => format!("worker failed (exit {code}): {line}"),
        (None, Some(line)) => format!("worker was stopped: {line}"),
        (Some(code), None) => format!("worker failed (exit {code})"),
        (None, None) => "worker was stopped".to_string(),
    }
}

/// The JSON a worker command printed, or what it refused with.
fn lecture_command_json(output: &WorkerOutput) -> Result<serde_json::Value, String> {
    if output.code != Some(0) {
        return Err(worker_failure_message(output));
    }
    worker::parse_worker_json_output(&output.stdout, &output.stderr, output.code)
}

/// What every per-source failure line of `apply-auto-names` starts with (`lecture_rename.py`:
/// "Couldn't name <path> after its title: ..." and "Couldn't finish an earlier change to <path>:
/// ..."). Its stderr holds other lines too, which are no failure of a source: `uv run` reports a
/// rebuilt environment there.
const AUTO_NAME_FAILURE_PREFIX: &str = "Couldn't ";

/// The per-source failure lines of an `apply-auto-names` that ended in an error.
fn auto_name_failure_lines(stderr: &str) -> Vec<String> {
    let mut lines = stderr_lines(stderr);
    lines.retain(|line| line.starts_with(AUTO_NAME_FAILURE_PREFIX));
    lines
}

/// `apply-auto-names`, read: a clean run, a run that named some sources and failed on others
/// (exit 1, the moves still on stdout, one failure line each on stderr: a partial success), or a
/// failure with nothing named. Only the worker's failure lines (`AUTO_NAME_FAILURE_PREFIX`) are
/// failures of sources. An error that is none of them (the library can't be written, an unknown
/// end) is the worker's last line, so a failure is never reported as nothing.
fn auto_names_result(output: &WorkerOutput) -> Result<AutoNamesResult, String> {
    let moves = worker::parse_worker_json_output(&output.stdout, "", Some(0))
        .ok()
        .and_then(|value| serde_json::from_value::<Vec<SourceMove>>(value).ok());
    match (output.code, moves) {
        (Some(0), Some(moves)) => Ok(AutoNamesResult { moves, failures: Vec::new() }),
        (Some(0), None) => Err("The worker's answer to apply-auto-names was not a list of moves.".into()),
        (_, Some(moves)) => {
            let mut failures = auto_name_failure_lines(&output.stderr);
            if failures.is_empty() {
                failures.push(worker_failure_message(output));
            }
            Ok(AutoNamesResult { moves, failures })
        }
        (_, None) => {
            let lines = auto_name_failure_lines(&output.stderr);
            if output.code == Some(1) && !lines.is_empty() {
                Err(lines.join("\n"))
            } else {
                Err(worker_failure_message(output))
            }
        }
    }
}

/// Everything a lecture command needs from the app, so a test can stand in for each part (the
/// app's own are built by `with_lecture_env`).
struct LectureEnv<'a> {
    /// The saved worker runs over SSH (D23): every lecture command refuses.
    remote: bool,
    hub: &'a JobHub,
    sink: &'a dyn jobs::EventSink,
    /// What to launch or sync now that a command ended and freed the library's waiting jobs.
    advance: &'a dyn Fn(jobs::Next),
    /// Run one worker command to its end.
    run_worker: &'a dyn Fn(&[&str], std::time::Duration) -> Result<WorkerOutput, String>,
    /// How long to wait for the repo lock, and for the flags lock.
    repo_lock_timeout: std::time::Duration,
    flags_lock_timeout: std::time::Duration,
}

/// A library-wide command registered with the scheduler. It ends, and the scheduler's waiting
/// jobs and owed sync are let go, when this drops, so an early return or a panic never leaves
/// the library blocked.
struct LibraryCommand<'a> {
    env: &'a LectureEnv<'a>,
    id: String,
    root: String,
}

impl<'a> LibraryCommand<'a> {
    /// Register the command, or `None` when the library is busy: a job runs or waits in it,
    /// another command runs, or the library is held (a sync running, or a sync conflict). The
    /// check and the start are one step, so no job or sync can start between them.
    fn begin(env: &'a LectureEnv<'a>, root: &str) -> Option<Self> {
        use std::sync::atomic::{AtomicU64, Ordering};
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let id = format!(
            "lecture-command-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        );
        let (ticket, placeholder) =
            crate::job_scheduler::library_command(id.clone(), root, jobs::now_nanos());
        match env.hub.submit(ticket, placeholder, env.sink) {
            Admit::Started => Some(LibraryCommand { env, id, root: root.to_string() }),
            Admit::Refused => None,
            Admit::Queued { .. } => {
                // `JobScheduler::submit` never queues a command (a scheduler test pins that), so
                // this arm cannot run. If a change to the scheduler ever got here, the ticket
                // must not stay behind: nobody holds a registration to finish it with.
                debug_assert!(false, "the scheduler queued a library-wide command");
                withdraw_queued_command(env, &id);
                None
            }
        }
    }

    /// Run a worker command under the registration: wait for the repo lock first, then run
    /// `before_worker` (a change the command makes itself, so it happens only once the command
    /// will really run: a lock that stays held fails it with nothing changed), then the worker.
    ///
    /// `Ok(None)` means the library came to be held while the command waited for the lock (a sync
    /// the app did not start, a committer's, ended in a conflict): `begin` admitted it, the hold
    /// is newer. Nothing ran and nothing changed, `before_worker` included; the caller refuses
    /// as it does for a hold that `begin` saw.
    fn run_after(
        &self,
        before_worker: impl FnOnce() -> Result<(), String>,
        sub_args: &[&str],
        deadline: std::time::Duration,
    ) -> Result<Option<WorkerOutput>, String> {
        let started = Instant::now();
        let timeout = self.env.repo_lock_timeout;
        if !jobs::wait_for_repo_lock_unless(Path::new(&self.root), || started.elapsed() >= timeout) {
            return Err("The library is busy. Try again in a moment.".into());
        }
        if self.library_is_held() {
            return Ok(None);
        }
        before_worker()?;
        (self.env.run_worker)(sub_args, deadline).map(Some)
    }

    /// `run_after` with nothing to do between the lock wait and the worker.
    fn run(
        &self,
        sub_args: &[&str],
        deadline: std::time::Duration,
    ) -> Result<Option<WorkerOutput>, String> {
        self.run_after(|| Ok(()), sub_args, deadline)
    }

    /// Whether the library is held now: a sync runs in it or a sync conflict holds it. The
    /// conflict has two signs, because either can come first: the sync writes its session file
    /// (`.arbor/sync-conflict.json`) and lets go of the repo lock, and only then does the hub
    /// hear the sync's outcome (the session file is the hold signal, Q39); a hub that already
    /// holds the library has heard it. Any one is a hold.
    fn library_is_held(&self) -> bool {
        sync_conflict_session_exists(&self.root) || self.env.hub.read(|sched| sched.is_held(&self.root))
    }

    /// Tell the hub what a finished command printed, so a sync conflict it caused holds the library.
    fn note_result(&self, result: &Result<serde_json::Value, String>) {
        self.env.hub.note_worker_result(&self.root, result, self.env.sink);
    }
}

impl Drop for LibraryCommand<'_> {
    fn drop(&mut self) {
        let next = self.env.hub.finish(&self.id, self.env.sink);
        (self.env.advance)(next);
    }
}

/// Whether `root` has an open sync conflict session. The same file `jobs::conflict_session_exists`
/// reads for the hub (that one is private to `jobs.rs`, outside this change's write scope).
fn sync_conflict_session_exists(root: &str) -> bool {
    Path::new(root).join(".arbor").join("sync-conflict.json").is_file()
}

/// Take a command ticket the scheduler left waiting out of the queue again, and start what its
/// leaving frees. No job row exists for it, so the queue is all there is to clean.
fn withdraw_queued_command(env: &LectureEnv, id: &str) {
    let (_outcome, next) = env.hub.cancel(id, env.sink);
    (env.advance)(next);
}

/// A digest key as the worker takes it, `digests/<stem>.md`, from either form the UI has: that,
/// or the library-wide ID `<class>/digests/<stem>.md`.
fn lecture_digest_key(course: &str, digest: &str) -> Result<String, String> {
    let parts: Vec<&str> = digest.split('/').collect();
    let key = match parts.as_slice() {
        ["digests", file] => format!("digests/{file}"),
        [owner, "digests", file] if *owner == course => format!("digests/{file}"),
        _ => return Err("Invalid digest path".into()),
    };
    let file = parts[parts.len() - 1];
    validate_path_component(file, "digest file")?;
    if !file.ends_with(".md") {
        return Err("Invalid digest path".into());
    }
    Ok(key)
}

/// A source's path relative to the library root, inside the class: `<class>/.../<file>`.
fn validate_lecture_source_path(course: &str, path: &str) -> Result<(), String> {
    let relative = Path::new(path);
    if relative.is_absolute()
        || relative
            .components()
            .any(|component| !matches!(component, Component::Normal(_)))
        || !path.starts_with(&format!("{course}/"))
        || path.len() <= course.len() + 1
    {
        return Err("Invalid path".into());
    }
    Ok(())
}

fn refuse_remote(env: &LectureEnv) -> Result<(), String> {
    if env.remote {
        return Err(REMOTE_UNAVAILABLE_MESSAGE.into());
    }
    Ok(())
}

/// Replace a lecture (RFC I5, D18): clear its reading state, then run `replace-lecture`, which
/// removes its cards, questions, progress and title, flags the source `rebuild`, and commits.
/// Safe to run twice. Refused while any job runs or waits in the library, or it is held (a sync
/// running, or a sync conflict).
fn replace_lecture_in(
    env: &LectureEnv,
    root: &str,
    course: &str,
    digest: &str,
) -> Result<ReplaceLectureResult, String> {
    refuse_remote(env)?;
    validate_path_component(course, "course name")?;
    let key = lecture_digest_key(course, digest)?;
    let lecture_id = format!("{course}/{key}");
    let Some(command) = LibraryCommand::begin(env, root) else {
        return Err(LIBRARY_BUSY_REPLACE.into());
    };
    // The reading-state entry goes before the worker (Q30): the worker's part can run again, this
    // one only finds nothing to remove. It goes once the repo lock is won, not before the wait,
    // so a lock that stays held fails the Replace with the lecture still read.
    let args = ["replace-lecture", "--root", root, "--course", course, "--digest", &key];
    let ran = command.run_after(
        || reading_state::remove_reading_entry_sync(root, &lecture_id).map(|_| ()),
        &args,
        REPLACE_LECTURE_DEADLINE,
    );
    let result = match ran {
        Ok(Some(output)) => lecture_command_json(&output),
        // The library came to be held while the command waited for the repo lock: nothing ran.
        Ok(None) => return Err(LIBRARY_BUSY_REPLACE.into()),
        Err(message) => Err(message),
    };
    command.note_result(&result);
    serde_json::from_value(result?).map_err(|e| format!("invalid worker answer: {e}"))
}

/// New lecture (RFC I8): move a source to `<name>-2.<ext>`, flagged for its auto-name, so the next
/// update digests it as a new file. Refused while any job runs or waits in the library, or it is
/// held (a sync running, or a sync conflict).
fn split_source_in(
    env: &LectureEnv,
    root: &str,
    course: &str,
    path: &str,
) -> Result<SourceMove, String> {
    refuse_remote(env)?;
    validate_path_component(course, "course name")?;
    validate_lecture_source_path(course, path)?;
    let Some(command) = LibraryCommand::begin(env, root) else {
        return Err(LIBRARY_BUSY_NEW_LECTURE.into());
    };
    let args = ["split-source", "--root", root, "--course", course, "--path", path];
    let result = match command.run(&args, SPLIT_SOURCE_DEADLINE) {
        Ok(Some(output)) => lecture_command_json(&output),
        // The library came to be held while the command waited for the repo lock: nothing ran.
        Ok(None) => return Err(LIBRARY_BUSY_NEW_LECTURE.into()),
        Err(message) => Err(message),
    };
    command.note_result(&result);
    serde_json::from_value(result?).map_err(|e| format!("invalid worker answer: {e}"))
}

/// Keep progress (RFC I8, Q67): a "Replace not finished" source keeps the lecture's progress and
/// is rebuilt: its `replace_pending` flag becomes `rebuild`. It edits only this machine's flags
/// file, so it asks the worker for nothing and works whatever state the lecture's digest is in.
/// Like the import's flag writes it takes the repo lock before the flags lock, never the other
/// way round, and a flags lock that stays held fails it with nothing changed. A source that is
/// not `replace_pending` is left as it is.
fn keep_progress_in(env: &LectureEnv, root: &str, course: &str, path: &str) -> Result<(), String> {
    refuse_remote(env)?;
    validate_path_component(course, "course name")?;
    validate_lecture_source_path(course, path)?;
    let _repo_lock = hold_repo_lock(Path::new(root), env.repo_lock_timeout)?;
    source_flags::update_flags_within(
        root,
        path,
        |flags| {
            if flags.replace_pending {
                flags.replace_pending = false;
                flags.rebuild = true;
            }
        },
        env.flags_lock_timeout,
    )?;
    Ok(())
}

/// Name flagged sources after their lectures (RFC I9, D19). Does nothing while a job runs or
/// waits in the library or it is held (a sync running, or a sync conflict), whoever asked: that
/// returns the same empty result as a run with nothing to name. Names some and fails on
/// others: the moves are returned with one line per failure, which is a partial success; nothing
/// named and something failed is an error carrying those lines.
fn apply_auto_names_in(env: &LectureEnv, root: &str) -> Result<AutoNamesResult, String> {
    refuse_remote(env)?;
    let Some(command) = LibraryCommand::begin(env, root) else {
        return Ok(AutoNamesResult::default());
    };
    let Some(output) = command.run(&["apply-auto-names", "--root", root], APPLY_AUTO_NAMES_DEADLINE)? else {
        // The library came to be held while the command waited for the repo lock: nothing ran.
        return Ok(AutoNamesResult::default());
    };
    let result = auto_names_result(&output);
    command.note_result(&match &result {
        Ok(done) => Ok(serde_json::to_value(&done.moves).unwrap_or_default()),
        Err(message) => Err(message.clone()),
    });
    result
}

/// Build the app's `LectureEnv` for one library and run `f` with it.
fn with_lecture_env<T>(
    app: &tauri::AppHandle,
    root: &str,
    f: impl FnOnce(&LectureEnv) -> Result<T, String>,
) -> Result<T, String> {
    let hub = app.state::<JobHub>();
    let run_worker = |sub_args: &[&str], deadline: std::time::Duration| {
        let pairs = worker_env_pairs(app, sub_args);
        let refs: Vec<(&str, &str)> = pairs
            .iter()
            .map(|(key, value)| (key.as_str(), value.as_str()))
            .collect();
        run_worker_capture(&repo_dir(app), sub_args, &refs, deadline)
    };
    let advance = |next: jobs::Next| worker::advance(app, next);
    let env = LectureEnv {
        remote: root_is_remote(app, root),
        hub: &hub,
        sink: app,
        advance: &advance,
        run_worker: &run_worker,
        repo_lock_timeout: REPO_LOCK_WAIT,
        flags_lock_timeout: source_flags::LOCK_TIMEOUT,
    };
    f(&env)
}

/// Replace a lecture: its reading state, cards, quiz questions, the confirming user's progress
/// and its title are removed, and its source is flagged for a full rebuild (RFC D18). `digest`
/// is `digests/<stem>.md` or `<class>/digests/<stem>.md`. Returns `{digest_file, removed:
/// {cards, questions, nodes, progress}}`. Rejects with the worker's one-line refusal (the source
/// file is missing, the file has more than one lecture, ...), with "A job is running in this
/// library. Replace the lecture when it finishes." while any job runs or waits in the library, a
/// sync runs in it or a sync conflict holds it (nothing is changed), with "The library is busy.
/// Try again in a moment." when a sync keeps the repo lock past the wait (the lecture's reading
/// state is kept),
/// and with "Not available with a remote worker yet" on an SSH worker.
#[tauri::command]
pub async fn replace_lecture(
    app: tauri::AppHandle,
    root: String,
    course: String,
    digest: String,
) -> Result<ReplaceLectureResult, String> {
    spawn_blocking_cmd(move || {
        with_lecture_env(&app, &root, |env| replace_lecture_in(env, &root, &course, &digest))
    })
    .await
}

/// New lecture: move a source of the class to `<name>-2.<ext>` so the next update digests it as
/// a new file; the old lecture stays as a lecture whose source is gone. `path` is the source's
/// path from the library root. Returns `{from, to}`, both from the library root. Rejects with
/// the worker's one-line refusal ("Invalid path", ...), with "A job is running in this library.
/// Try again when it finishes." while any job runs or waits in the library, a sync runs in it or
/// a sync conflict holds it, and with "Not available with a remote worker yet" on an SSH worker.
/// The caller suppresses the folder watcher and refreshes the library queries; no toast.
#[tauri::command]
pub async fn split_source(
    app: tauri::AppHandle,
    root: String,
    course: String,
    path: String,
) -> Result<SourceMove, String> {
    spawn_blocking_cmd(move || {
        with_lecture_env(&app, &root, |env| split_source_in(env, &root, &course, &path))
    })
    .await
}

/// Keep progress on a "Replace not finished" source: the flag `replace_pending` becomes
/// `rebuild`, and the source is digested again into its lecture, which keeps its progress.
/// Returns nothing. Rejects, changing nothing, with "Couldn't update the library's flags. Try
/// again." when the flags file stays locked, with "The library is busy. Try again in a moment."
/// when a sync or another writer holds the repo lock past the wait, with "The library's flags
/// file <path> is damaged, …" when that file can't be read, and with "Not available with a
/// remote worker yet" on an SSH worker. Works when the lecture's digest file is gone.
#[tauri::command]
pub async fn keep_progress(
    app: tauri::AppHandle,
    root: String,
    course: String,
    path: String,
) -> Result<(), String> {
    spawn_blocking_cmd_unit(move || {
        with_lecture_env(&app, &root, |env| keep_progress_in(env, &root, &course, &path))
    })
    .await
}

/// Name every flagged source after its lecture's title (RFC I9). The caller runs it at start and
/// each time the library has gone from busy to idle, with the folder watcher suppressed, and
/// refreshes the library queries when `moves` is not empty. "Idle" means the library's
/// `arbor://sync-state` is idle with 0 running, that is, after the job's own sync: a call at
/// `arbor://job-finished` comes while that sync has begun, so it is skipped. This call itself
/// registers as a library-wide command, so it makes the library emit `{idle, running: 1}` and
/// then `{idle, running: 0}`, the same edge a job that ends without a commit makes: the caller
/// must not take its own call's edge as a new busy-to-idle (ignore the library's sync-state
/// edges while its own call is in flight; the command emits its `{idle, running: 0}` before
/// it returns), or every call asks for the next one without end. Returns
/// `{moves: [{from, to}], failures: [line]}`: `moves` is empty while a job runs or waits, a sync
/// runs or a sync conflict holds the library (nothing was done, and the result does not say so:
/// an empty result may mean the call was skipped, so ask again at the next idle) and when no
/// source needed a name; `failures` has a line for each source that could not be named while
/// others were (those keep their flag and are tried again at the next idle). Rejects with the
/// failure lines when nothing could be named, and with "Not available with a remote worker yet"
/// on an SSH worker, where the caller never asks.
#[tauri::command]
pub async fn apply_auto_names(
    app: tauri::AppHandle,
    root: String,
) -> Result<AutoNamesResult, String> {
    spawn_blocking_cmd(move || with_lecture_env(&app, &root, |env| apply_auto_names_in(env, &root)))
        .await
}

#[tauri::command]
pub async fn list_digests(root: String, course: String) -> Result<Vec<DigestInfo>, String> {
    spawn_blocking_cmd(move || {
        if course.contains('/') || course.contains('\\') || course.contains("..") {
            return Err("Invalid course name".into());
        }
        let root_path = Path::new(&root);
        let digests_dir = root_path.join(&course).join("digests");
        if !digests_dir.is_dir() {
            return Ok(vec![]);
        }
        let manifest = load_arbor_course_manifest(&root_path.join(&course));
        let units_override = read_course_units_override(root_path, &course);
        let manifest_ref = manifest.as_ref();
        let mut digests = Vec::new();
        for entry in std::fs::read_dir(&digests_dir).map_err(|e| e.to_string())? {
            let entry = entry.map_err(|e| e.to_string())?;
            if entry.file_type().map_err(|e| e.to_string())?.is_file()
                && entry.path().extension().and_then(|e| e.to_str()) == Some("md")
            {
                let file_name = entry.file_name().to_string_lossy().into_owned();
                let stem = file_name
                    .strip_suffix(".md")
                    .unwrap_or(&file_name)
                    .to_string();
                let date = date_from_stem(&stem);
                let title = std::fs::read_to_string(entry.path())
                    .ok()
                    .and_then(|text| markdown_title(&text))
                    .unwrap_or_else(|| date.clone());
                let digest_rel = format!("digests/{file_name}");
                let (unit, source_path) =
                    digest_unit_and_source(&course, &digest_rel, manifest_ref, &units_override);
                digests.push(DigestInfo {
                    title,
                    date,
                    path: format!("{course}/digests/{file_name}"),
                    unit,
                    source_path,
                });
            }
        }
        digests.sort_by(|a, b| b.path.cmp(&a.path));
        Ok(digests)
    })
    .await
}

fn resolve_in_root(root: &str, relative: &str) -> Result<PathBuf, String> {
    let relative_path = Path::new(relative);
    if relative_path.is_absolute()
        || relative_path
            .components()
            .any(|component| !matches!(component, Component::Normal(_)))
    {
        return Err("Invalid path".into());
    }
    let root_path = Path::new(root);
    let joined = root_path.join(relative_path);
    let canon_root = root_path
        .canonicalize()
        .map_err(|_| "Invalid path".to_string())?;
    let canon_joined = match joined.canonicalize() {
        Ok(path) => path,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Err(format!("File not found: {relative}"));
        }
        Err(_) => return Err("Invalid path".into()),
    };
    if !canon_joined.starts_with(&canon_root) {
        return Err("Invalid path".into());
    }
    Ok(canon_joined)
}

#[tauri::command]
pub async fn read_markdown(root: String, relative_path: String) -> Result<String, String> {
    spawn_blocking_cmd(move || {
        let path = resolve_in_root(&root, &relative_path)?;
        if !path.is_file() {
            return Err(format!("File not found: {relative_path}"));
        }
        std::fs::read_to_string(&path).map_err(|e| e.to_string())
    })
    .await
}

#[tauri::command]
pub async fn save_knowledge_settings(root: String, settings: KnowledgeSettings) -> Result<(), String> {
    spawn_blocking_cmd_unit(move || {
        let arbor_dir = Path::new(&root).join(".arbor");
        std::fs::create_dir_all(&arbor_dir).map_err(|e| e.to_string())?;
        let text = serde_json::to_string_pretty(&settings).map_err(|e| e.to_string())?;
        std::fs::write(arbor_dir.join("settings.json"), text).map_err(|e| e.to_string())
    })
    .await
}

#[tauri::command]
pub async fn get_knowledge_settings(root: String) -> Result<KnowledgeSettings, String> {
    spawn_blocking_cmd(move || {
        let path = Path::new(&root).join(".arbor").join("settings.json");
        if !path.is_file() {
            return Ok(KnowledgeSettings::default());
        }
        let text = std::fs::read_to_string(&path).map_err(|e| e.to_string())?;
        serde_json::from_str(&text).map_err(|e| e.to_string())
    })
    .await
}

pub(crate) fn validate_path_component(value: &str, label: &str) -> Result<(), String> {
    if value.is_empty() || value.contains('/') || value.contains('\\') || value.contains("..") {
        return Err(format!("Invalid {label}"));
    }
    Ok(())
}

fn is_safe_user_dir(email: &str) -> bool {
    !email.is_empty()
        && email != "."
        && email != ".."
        && !email.contains('/')
        && !email.contains('\\')
        && !email.contains("..")
}

pub(crate) fn git_user_dirname(root: &str) -> Result<String, String> {
    let output = Command::new("git")
        .args(["-C", root, "config", "--get", "user.email"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .map_err(|e| e.to_string())?;
    let email = if output.status.success() {
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    } else {
        String::new()
    };
    Ok(if is_safe_user_dir(&email) {
        email
    } else {
        "arbor@localhost".to_string()
    })
}

fn migrate_derived_file(old: &Path, new: &Path, bak: &Path) -> Result<(), String> {
    if new.is_file() {
        return Ok(());
    }
    if !old.is_file() {
        return Ok(());
    }
    if let Some(parent) = new.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    std::fs::copy(old, new).map_err(|e| e.to_string())?;
    if !bak.is_file() {
        std::fs::rename(old, bak).map_err(|e| e.to_string())?;
    } else {
        std::fs::remove_file(old).map_err(|e| e.to_string())?;
    }
    Ok(())
}

#[tauri::command]
pub async fn read_study_json(
    root: String,
    course: String,
    file: String,
) -> Result<serde_json::Value, String> {
    spawn_blocking_cmd(move || {
        validate_path_component(&course, "course name")?;
        validate_path_component(&file, "study file")?;
        let path = Path::new(&root).join(course).join("study").join(file);
        let bytes = std::fs::read(path).map_err(|e| e.to_string())?;
        serde_json::from_slice(&bytes).map_err(|e| e.to_string())
    })
    .await
}

fn flashcard_progress_path(root: &str, course: &str) -> Result<PathBuf, String> {
    validate_path_component(course, "course name")?;
    let dirname = git_user_dirname(root)?;
    let new_path = Path::new(root)
        .join(".arbor")
        .join("users")
        .join(&dirname)
        .join("local")
        .join(format!("{course}.flashcards.json"));
    let old_path = Path::new(root)
        .join(".arbor")
        .join("progress")
        .join(format!("{course}.flashcards.json"));
    let bak_path = old_path.with_extension("json.bak");
    migrate_derived_file(&old_path, &new_path, &bak_path)?;
    Ok(new_path)
}

#[tauri::command]
pub async fn read_flashcard_progress(root: String, course: String) -> Result<serde_json::Value, String> {
    spawn_blocking_cmd(move || {
        let path = flashcard_progress_path(&root, &course)?;
        if !path.is_file() {
            return Ok(serde_json::json!({}));
        }
        let bytes = std::fs::read(path).map_err(|e| e.to_string())?;
        let value: serde_json::Value = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
        if !value.is_object() {
            return Err("Flashcard progress must be a JSON object".into());
        }
        Ok(value)
    })
    .await
}

#[tauri::command]
pub async fn write_flashcard_progress(
    root: String,
    course: String,
    data: serde_json::Value,
) -> Result<(), String> {
    spawn_blocking_cmd_unit(move || {
        if !data.is_object() {
            return Err("Flashcard progress must be a JSON object".into());
        }
        let path = flashcard_progress_path(&root, &course)?;
        let parent = path
            .parent()
            .ok_or_else(|| "Invalid progress path".to_string())?;
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        let mut bytes = serde_json::to_vec_pretty(&data).map_err(|e| e.to_string())?;
        bytes.push(b'\n');
        let temp = path.with_extension("json.tmp");
        std::fs::write(&temp, bytes).map_err(|e| e.to_string())?;
        std::fs::rename(temp, path).map_err(|e| e.to_string())
    })
    .await
}

fn quiz_progress_path(root: &str, course: &str) -> Result<PathBuf, String> {
    validate_path_component(course, "course name")?;
    let dirname = git_user_dirname(root)?;
    let new_path = Path::new(root)
        .join(".arbor")
        .join("users")
        .join(&dirname)
        .join("local")
        .join(format!("{course}.quiz.json"));
    let old_path = Path::new(root)
        .join(".arbor")
        .join("progress")
        .join(format!("{course}.quiz.json"));
    let bak_path = old_path.with_extension("json.bak");
    migrate_derived_file(&old_path, &new_path, &bak_path)?;
    Ok(new_path)
}

#[tauri::command]
pub async fn read_quiz_progress(root: String, course: String) -> Result<serde_json::Value, String> {
    spawn_blocking_cmd(move || {
        let path = quiz_progress_path(&root, &course)?;
        if !path.is_file() {
            return Ok(serde_json::json!({}));
        }
        let bytes = std::fs::read(path).map_err(|e| e.to_string())?;
        let value: serde_json::Value = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
        if !value.is_object() {
            return Err("Quiz progress must be a JSON object".into());
        }
        Ok(value)
    })
    .await
}

pub fn build_study_progress_argv(
    root: &str,
    course: &str,
    action: &str,
    id: Option<&str>,
    result: Option<&str>,
    digest: Option<&str>,
    heading: Option<&str>,
    write_id: Option<&str>,
) -> Result<Vec<String>, String> {
    let mut argv = vec![
        "study-progress".to_string(),
        "--root".to_string(),
        root.to_string(),
        "--course".to_string(),
        course.to_string(),
    ];
    match action {
        "due" | "weak" | "recommend" | "overview" | "stats" | "digest-stats" => {
            argv.push(action.to_string());
        }
        "grade" | "quiz" => {
            let card_id = id.ok_or_else(|| format!("{action} requires id"))?;
            let outcome = result.ok_or_else(|| format!("{action} requires result"))?;
            argv.push(action.to_string());
            argv.push("--id".to_string());
            argv.push(card_id.to_string());
            argv.push("--result".to_string());
            argv.push(outcome.to_string());
            if let Some(d) = digest {
                if !d.is_empty() {
                    argv.push("--digest".to_string());
                    argv.push(d.to_string());
                }
            }
            argv.push("--heading".to_string());
            argv.push(heading.unwrap_or("").to_string());
            if let Some(wid) = write_id {
                if !wid.is_empty() {
                    argv.push("--write-id".to_string());
                    argv.push(wid.to_string());
                }
            }
        }
        _ => return Err(format!("unknown study-progress action: {action}")),
    }
    Ok(argv)
}

fn study_progress_argv_refs(argv: &[String]) -> Vec<&str> {
    argv.iter().map(String::as_str).collect()
}

#[tauri::command]
pub async fn study_progress(
    app: tauri::AppHandle,
    root: String,
    course: String,
    action: String,
    id: Option<String>,
    result: Option<String>,
    digest: Option<String>,
    heading: Option<String>,
    write_id: Option<String>,
) -> Result<serde_json::Value, String> {
    spawn_blocking_cmd(move || {
        let argv = build_study_progress_argv(
            &root,
            &course,
            &action,
            id.as_deref(),
            result.as_deref(),
            digest.as_deref(),
            heading.as_deref(),
            write_id.as_deref(),
        )?;
        let refs = study_progress_argv_refs(&argv);
        run_worker_json_app(&app, &refs)
    })
    .await
}

fn validate_exam_date(value: &str) -> Result<String, String> {
    let trimmed = value.trim();
    if trimmed.len() != 10 {
        return Err("exam date must be YYYY-MM-DD".into());
    }
    let bytes = trimmed.as_bytes();
    if bytes[4] != b'-' || bytes[7] != b'-' {
        return Err("exam date must be YYYY-MM-DD".into());
    }
    for (index, byte) in bytes.iter().enumerate() {
        if index == 4 || index == 7 {
            continue;
        }
        if !byte.is_ascii_digit() {
            return Err("exam date must be YYYY-MM-DD".into());
        }
    }
    Ok(trimmed.to_string())
}

pub fn build_study_plan_argv(
    root: &str,
    course: &str,
    provider: &str,
    model: &str,
    exam_date: Option<&str>,
) -> Result<Vec<String>, String> {
    if model.trim().is_empty() {
        return Err("model is required".into());
    }
    let mut argv = vec![
        "study-plan".to_string(),
        "--root".to_string(),
        root.to_string(),
        "--course".to_string(),
        course.to_string(),
        "--provider".to_string(),
        provider.to_string(),
        "--model".to_string(),
        model.to_string(),
    ];
    if let Some(date) = exam_date {
        let trimmed = date.trim();
        if !trimmed.is_empty() {
            let validated = validate_exam_date(trimmed)?;
            argv.push("--exam-date".to_string());
            argv.push(validated);
        }
    }
    Ok(argv)
}

#[tauri::command]
pub async fn study_plan(
    app: tauri::AppHandle,
    root: String,
    course: String,
    provider: Option<String>,
    model: String,
    exam_date: Option<String>,
) -> Result<serde_json::Value, String> {
    spawn_blocking_cmd(move || {
        let provider_id = default_provider_id(provider);
        let argv = build_study_plan_argv(
            &root,
            &course,
            &provider_id,
            &model,
            exam_date.as_deref(),
        )?;
        let refs = study_progress_argv_refs(&argv);
        run_worker_json_app(&app, &refs)
    })
    .await
}

fn validate_plan_course(course: &str) -> Result<(), String> {
    validate_path_component(course, "course")?;
    if is_reserved_course_name(course) {
        return Err(format!("{course} is a reserved name and cannot be used as a class"));
    }
    Ok(())
}

pub fn build_study_plan_toggle_argv(
    root: &str,
    course: &str,
    task: &str,
    done: bool,
) -> Result<Vec<String>, String> {
    validate_plan_course(course)?;
    if task.len() != 10 || !task.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return Err("task must be a 10-character hex id".into());
    }
    Ok(vec![
        "study-plan".to_string(),
        "--root".to_string(),
        root.to_string(),
        "--course".to_string(),
        course.to_string(),
        "toggle".to_string(),
        "--task".to_string(),
        task.to_string(),
        "--done".to_string(),
        done.to_string(),
    ])
}

pub fn build_study_plan_status_argv(root: &str, course: &str) -> Result<Vec<String>, String> {
    validate_plan_course(course)?;
    Ok(vec![
        "study-plan".to_string(),
        "--root".to_string(),
        root.to_string(),
        "--course".to_string(),
        course.to_string(),
        "status".to_string(),
    ])
}

#[tauri::command]
pub async fn study_plan_toggle(
    app: tauri::AppHandle,
    root: String,
    course: String,
    task: String,
    done: bool,
) -> Result<serde_json::Value, String> {
    spawn_blocking_cmd(move || {
        let argv = build_study_plan_toggle_argv(&root, &course, &task, done)?;
        let refs = study_progress_argv_refs(&argv);
        run_worker_json_app(&app, &refs)
    })
    .await
}

#[tauri::command]
pub async fn study_plan_status(
    app: tauri::AppHandle,
    root: String,
    course: String,
) -> Result<serde_json::Value, String> {
    spawn_blocking_cmd(move || {
        let argv = build_study_plan_status_argv(&root, &course)?;
        let refs = study_progress_argv_refs(&argv);
        run_worker_json_app(&app, &refs)
    })
    .await
}

pub fn build_study_today_argv(root: &str, now: Option<&str>) -> Vec<String> {
    let mut argv = vec![
        "study-today".to_string(),
        "--root".to_string(),
        root.to_string(),
    ];
    if let Some(instant) = now {
        let trimmed = instant.trim();
        if !trimmed.is_empty() {
            argv.push("--now".to_string());
            argv.push(trimmed.to_string());
        }
    }
    argv
}

#[tauri::command]
pub async fn study_today(
    app: tauri::AppHandle,
    root: String,
    now: Option<String>,
) -> Result<serde_json::Value, String> {
    spawn_blocking_cmd(move || {
        let argv = build_study_today_argv(&root, now.as_deref());
        let refs = study_progress_argv_refs(&argv);
        run_worker_json_app(&app, &refs)
    })
    .await
}

pub fn build_append_card_argv(
    root: &str,
    course: &str,
    front: &str,
    back: &str,
    digest: &str,
    heading: Option<&str>,
    page: Option<&str>,
) -> Result<Vec<String>, String> {
    if front.trim().is_empty() {
        return Err("front is required".into());
    }
    if back.trim().is_empty() {
        return Err("back is required".into());
    }
    if digest.trim().is_empty() {
        return Err("digest is required".into());
    }
    let mut argv = vec![
        "append-card".to_string(),
        "--root".to_string(),
        root.to_string(),
        "--course".to_string(),
        course.to_string(),
        "--front".to_string(),
        front.to_string(),
        "--back".to_string(),
        back.to_string(),
        "--digest".to_string(),
        digest.to_string(),
    ];
    if let Some(h) = heading {
        let trimmed = h.trim();
        if !trimmed.is_empty() {
            argv.push("--heading".to_string());
            argv.push(trimmed.to_string());
        }
    }
    if let Some(p) = page {
        let trimmed = p.trim();
        if !trimmed.is_empty() {
            argv.push("--page".to_string());
            argv.push(trimmed.to_string());
        }
    }
    Ok(argv)
}

fn append_card_blocked(remote: bool, job_running: bool) -> Option<String> {
    if remote && job_running {
        return Some(
            "A study job is running on the SSH worker. Make the card when it finishes.".into(),
        );
    }
    None
}

#[tauri::command]
pub async fn append_card(
    app: tauri::AppHandle,
    root: String,
    course: String,
    front: String,
    back: String,
    digest: String,
    heading: Option<String>,
    page: Option<String>,
) -> Result<serde_json::Value, String> {
    spawn_blocking_cmd(move || {
        // A remote (SSH) study job copies the worker's deck back over the
        // local one when it finishes, which would drop a card made meanwhile.
        let remote = matches!(
            settings::transport_for_root(&settings::load(&app), &root),
            Ok(crate::transport::WorkerTransport::Ssh { .. })
        );
        let busy = app
            .state::<JobHub>()
            .read(|scheduler| scheduler.is_active_for(&root, None));
        if let Some(message) = append_card_blocked(remote, busy) {
            return Err(message);
        }
        let argv = build_append_card_argv(
            &root,
            &course,
            &front,
            &back,
            &digest,
            heading.as_deref(),
            page.as_deref(),
        )?;
        let refs = study_progress_argv_refs(&argv);
        run_worker_json_app(&app, &refs)
    })
    .await
}

fn rename_lecture_blocked(job_running: bool) -> Option<String> {
    // An Update holds the class manifest in memory and saves it at the end, which would put the
    // old source name back and make the renamed file look new.
    if job_running {
        return Some("A job is running in this library. Rename the lecture when it finishes.".into());
    }
    None
}

fn build_rename_lecture_argv(
    root: &str,
    course: &str,
    digest: &str,
    title: &str,
) -> Result<Vec<String>, String> {
    validate_path_component(course, "course name")?;
    let title = title.trim();
    if title.is_empty() {
        return Err("The title can't be empty.".into());
    }
    Ok(vec![
        "rename-lecture".into(),
        "--root".into(),
        root.into(),
        "--course".into(),
        course.into(),
        "--digest".into(),
        digest.into(),
        "--title".into(),
        title.into(),
    ])
}

/// Rename a lecture: the digest's `# title` and, when the lecture owns it, its source file.
/// The dated digest file keeps its name, so progress, chats and citations stay attached.
#[tauri::command]
pub async fn rename_lecture(
    app: tauri::AppHandle,
    root: String,
    course: String,
    digest: String,
    title: String,
) -> Result<serde_json::Value, String> {
    spawn_blocking_cmd(move || {
        // Any running or queued job in the library, not just this class: a job's commit and
        // this rename's commit share the repo.
        let busy = app
            .state::<JobHub>()
            .read(|scheduler| scheduler.is_active_for(&root, None));
        if let Some(message) = rename_lecture_blocked(busy) {
            return Err(message);
        }
        let argv = build_rename_lecture_argv(&root, &course, &digest, &title)?;
        let refs: Vec<&str> = argv.iter().map(String::as_str).collect();
        run_worker_json_app(&app, &refs)
    })
    .await
}

#[tauri::command]
pub async fn write_quiz_progress(
    root: String,
    course: String,
    data: serde_json::Value,
) -> Result<(), String> {
    spawn_blocking_cmd_unit(move || {
        if !data.is_object() {
            return Err("Quiz progress must be a JSON object".into());
        }
        let path = quiz_progress_path(&root, &course)?;
        let parent = path
            .parent()
            .ok_or_else(|| "Invalid progress path".to_string())?;
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        let mut bytes = serde_json::to_vec_pretty(&data).map_err(|e| e.to_string())?;
        bytes.push(b'\n');
        let temp = path.with_extension("json.tmp");
        std::fs::write(&temp, bytes).map_err(|e| e.to_string())?;
        std::fs::rename(temp, path).map_err(|e| e.to_string())
    })
    .await
}

#[derive(serde::Deserialize)]
struct StaleManifest {
    artifacts: HashMap<String, StaleArtifact>,
}

#[derive(serde::Deserialize)]
struct StaleArtifact {
    content_sha256: String,
}

#[tauri::command]
pub async fn study_artifact_stale(root: String, course: String, skill: String) -> Result<bool, String> {
    spawn_blocking_cmd(move || {
        validate_path_component(&course, "course name")?;
        validate_path_component(&skill, "skill name")?;
        let course_dir = Path::new(&root).join(course);
        let manifest_path = course_dir.join("study").join("manifest.json");
        if !manifest_path.is_file() {
            return Ok(false);
        }
        let manifest: StaleManifest =
            serde_json::from_slice(&std::fs::read(manifest_path).map_err(|e| e.to_string())?)
                .map_err(|e| e.to_string())?;
        let Some(artifact) = manifest.artifacts.get(&skill) else {
            return Ok(false);
        };
        let digests_dir = course_dir.join("digests");
        let mut paths = std::fs::read_dir(digests_dir)
            .map_err(|e| e.to_string())?
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| path.extension().and_then(|ext| ext.to_str()) == Some("md"))
            .collect::<Vec<_>>();
        paths.sort();
        let mut hasher = Sha256::new();
        for path in paths {
            hasher.update(std::fs::read(path).map_err(|e| e.to_string())?);
        }
        let current = hasher
            .finalize()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        Ok(current != artifact.content_sha256)
    })
    .await
}

/// The chat scope of the whole library: Ask across every class. It starts with a dot, so no
/// class folder can take it (dot folders are internal and never listed as classes).
pub(crate) const LIBRARY_CHAT_SCOPE: &str = ".library";

pub(crate) fn validate_chat_course(course: &str) -> Result<(), String> {
    if course == LIBRARY_CHAT_SCOPE {
        return Ok(());
    }
    validate_path_component(course, "course name")?;
    if is_reserved_course_name(course) {
        return Err(format!(
            "{course} is a reserved name and cannot be used as a class"
        ));
    }
    Ok(())
}

pub(crate) fn chat_history_path(root: &str, course: &str) -> Result<PathBuf, String> {
    validate_chat_course(course)?;
    let dirname = git_user_dirname(root)?;
    let new_path = Path::new(root)
        .join(".arbor")
        .join("users")
        .join(&dirname)
        .join("chat")
        .join(format!("{course}.jsonl"));
    if new_path
        .components()
        .any(|component| matches!(component, Component::ParentDir))
    {
        return Err("Invalid course name".into());
    }
    let old_path = Path::new(root)
        .join(".arbor")
        .join("chat")
        .join(format!("{course}.jsonl"));
    let bak_path = old_path.with_file_name(format!("{course}.jsonl.bak"));
    migrate_derived_file(&old_path, &new_path, &bak_path)?;
    Ok(new_path)
}

fn kill_and_reap_child(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

pub(crate) fn validate_chat_line_role(line: &serde_json::Value) -> Result<(), String> {
    let role = line
        .get("role")
        .and_then(|value| value.as_str())
        .ok_or_else(|| "Chat line must have a role".to_string())?;
    if role == "user" || role == "assistant" {
        Ok(())
    } else {
        Err(format!("Invalid chat line role: {role}"))
    }
}

pub(crate) fn validate_chat_mode(mode: &str) -> Result<(), String> {
    if mode == "ask" || mode == "explain" {
        Ok(())
    } else {
        Err(format!("Invalid chat mode: {mode}"))
    }
}

#[derive(Clone, serde::Deserialize)]
pub struct ChatFocusPayload {
    pub digest: String,
    pub heading: Option<String>,
    pub text: String,
}

const CHAT_FOCUS_TEXT_REJECT_CHARS: usize = 100_000;

pub(crate) fn validate_chat_focus_text(text: &str) -> Result<(), String> {
    if text.chars().count() > CHAT_FOCUS_TEXT_REJECT_CHARS {
        return Err(format!(
            "focus text exceeds maximum size ({CHAT_FOCUS_TEXT_REJECT_CHARS} characters)"
        ));
    }
    Ok(())
}

/// Ticked lectures and "Ask about this" passages belong to one class: a library-wide question
/// carrying either is refused, so it never turns into a class question by accident.
pub(crate) fn validate_library_chat_scope(
    course: &str,
    digests: Option<&[String]>,
    has_focus: bool,
) -> Result<(), String> {
    if course == LIBRARY_CHAT_SCOPE && (digests.is_some_and(|forms| !forms.is_empty()) || has_focus)
    {
        return Err(
            "A library-wide question takes no lectures or passage; ask it in the class.".into(),
        );
    }
    Ok(())
}

pub(crate) fn chat_worker_stdin_payload(
    root: &str,
    course: &str,
    question: &str,
    mode: &str,
    provider: &str,
    model: &str,
    history: &[serde_json::Value],
    digests: Option<&[String]>,
    focus: Option<&ChatFocusPayload>,
) -> serde_json::Value {
    // The library scope reaches the worker as no course: retrieval then spans every class.
    let course_value = if course == LIBRARY_CHAT_SCOPE {
        serde_json::Value::Null
    } else {
        serde_json::json!(course)
    };
    let mut payload = serde_json::json!({
        "root": root,
        "course": course_value,
        "question": question,
        "mode": mode,
        "provider": provider,
        "model": model,
        "history": history,
    });
    if let Some(list) = digests.filter(|forms| !forms.is_empty()) {
        payload["digests"] = serde_json::json!(list);
    }
    if let Some(focus_payload) = focus {
        let text = focus_payload.text.trim();
        let mut focus_obj = serde_json::json!({
            "digest": focus_payload.digest,
            "text": text,
        });
        if let Some(heading) = &focus_payload.heading {
            focus_obj["heading"] = serde_json::json!(heading);
        }
        payload["focus"] = focus_obj;
    }
    payload
}

#[tauri::command]
pub async fn start_chat(
    app: tauri::AppHandle,
    on_event: Channel<serde_json::Value>,
    root: String,
    course: String,
    question: String,
    mode: String,
    provider: Option<String>,
    model: String,
    history: Vec<serde_json::Value>,
    digests: Option<Vec<String>>,
    focus: Option<ChatFocusPayload>,
) -> Result<(), String> {
    spawn_blocking_cmd_unit(move || {
        use crate::reading_state::validate_digest_path;
        validate_chat_course(&course)?;
        validate_chat_mode(&mode)?;
        validate_library_chat_scope(&course, digests.as_deref(), focus.is_some())?;
        if let Some(list) = digests.as_ref().filter(|forms| !forms.is_empty()) {
            for form in list {
                validate_digest_path(form)?;
                let prefix = format!("{course}/");
                if !form.starts_with(&prefix) {
                    return Err(format!("digest is not in course {course}: {form}"));
                }
            }
        }
        if let Some(focus_payload) = &focus {
            validate_digest_path(&focus_payload.digest)?;
            let prefix = format!("{course}/");
            if !focus_payload.digest.starts_with(&prefix) {
                return Err(format!(
                    "digest is not in course {course}: {}",
                    focus_payload.digest
                ));
            }
            validate_chat_focus_text(&focus_payload.text)?;
        }
        if model.trim().is_empty() {
            return Err("Model is required".into());
        }
        let provider_id = default_provider_id(provider);
        let label = settings::provider_label(&provider_id);
        let auth = cached_auth(&app, &WorkerTransport::Local, &provider_id, false)?;
        let authenticated = auth
            .get("authenticated")
            .and_then(|value| value.as_bool())
            .unwrap_or(false);
        if !authenticated {
            return Err(
                auth
                    .get("reason")
                    .and_then(|value| value.as_str())
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("{label} is not authenticated")),
            );
        }

        let app_dir = repo_dir(&app);
        let chat_env_pairs = {
            let settings = settings::load(&app);
            let store = OsSecretStore;
            secrets::worker_env_for_provider_id(&provider_id, &store, &settings)
        };
        let sidecar = worker::packaged_sidecar();
        let argv = worker::resolve_worker_argv(
            &|key| std::env::var(key).ok(),
            &worker::default_python_dir(&app_dir),
            &["chat"],
            sidecar.as_deref(),
        );
        if let Some(err) = worker::uv_project_missing_error(&argv) {
            return Err(err);
        }

        let payload = chat_worker_stdin_payload(
            &root,
            &course,
            &question,
            &mode,
            &provider_id,
            model.trim(),
            &history,
            digests.as_deref(),
            focus.as_ref(),
        );
        let stdin_body = serde_json::to_string(&payload).map_err(|e| e.to_string())?;

        std::thread::spawn(move || {
            let send_exit = |code: i32| {
                let _ = on_event.send(serde_json::json!({
                    "type": "worker_exit",
                    "code": code,
                }));
            };
            if let Some(err) = worker::uv_project_missing_error(&argv) {
                let _ = on_event.send(serde_json::json!({
                    "type": "error",
                    "message": err,
                }));
                send_exit(-1);
                return;
            }
            let env_refs: Vec<(&str, &str)> = chat_env_pairs
                .iter()
                .map(|(key, value)| (key.as_str(), value.as_str()))
                .collect();
            let mut command = worker::worker_command(&argv[0]);
            command
                .args(&argv[1..])
                .env("PATH", worker::process_path_for_spawn())
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            secrets::apply_env_pairs(&mut command, &env_refs);
            let mut child = match command.spawn() {
                Ok(child) => child,
                Err(error) => {
                    let _ = on_event.send(serde_json::json!({
                        "type": "error",
                        "message": format!("failed to launch worker: {error}"),
                    }));
                    send_exit(-1);
                    return;
                }
            };
            if let Some(mut stdin) = child.stdin.take() {
                if stdin.write_all(stdin_body.as_bytes()).is_err() {
                    let _ = on_event.send(serde_json::json!({
                        "type": "error",
                        "message": "failed to write chat request to worker",
                    }));
                    kill_and_reap_child(&mut child);
                    send_exit(-1);
                    return;
                }
            }
            if let Some(stdout) = child.stdout.take() {
                use std::io::BufRead;
                let reader = std::io::BufReader::new(stdout);
                for line in reader.lines().map_while(Result::ok) {
                    if let Ok(value) = serde_json::from_str::<serde_json::Value>(&line) {
                        let _ = on_event.send(value);
                    }
                }
            }
            let code = child.wait().ok().and_then(|status| status.code()).unwrap_or(-1);
            send_exit(code);
        });

        Ok(())
    })
    .await
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_remote_update_with_no_files_is_refused_before_a_job_starts() {
        assert!(super::remote_update_needs_files(true, 0).is_err());
        assert!(super::remote_update_needs_files(true, 2).is_ok());
        assert!(super::remote_update_needs_files(false, 0).is_ok());
    }

    fn picked(path: &str) -> Selection {
        Selection {
            path: path.to_string(),
            ranges: None,
        }
    }

    #[test]
    fn start_update_makes_one_job_per_class_keeping_the_picked_files_in_order() {
        let selections = vec![
            picked("Bio/a.pdf"),
            picked("Chem/x.pdf"),
            picked("Bio/b.pdf"),
        ];

        let classes = super::split_selections_by_class(&selections).unwrap();

        assert_eq!(
            classes,
            vec![
                super::ClassSelection {
                    course: "Bio".to_string(),
                    selections: vec![picked("Bio/a.pdf"), picked("Bio/b.pdf")],
                },
                super::ClassSelection {
                    course: "Chem".to_string(),
                    selections: vec![picked("Chem/x.pdf")],
                },
            ],
            "two classes make two jobs, so start_update returns two ids"
        );
    }

    #[test]
    fn start_update_refuses_a_file_outside_any_class_before_any_job_is_created() {
        for bad in ["a.pdf", "../Bio/a.pdf", "  "] {
            let selections = vec![picked("Bio/a.pdf"), picked(bad)];
            assert!(
                super::split_selections_by_class(&selections).is_err(),
                "{bad:?} must be refused"
            );
        }
    }

    #[test]
    fn a_local_job_takes_its_class_and_an_ssh_job_takes_the_whole_library() {
        let ssh = WorkerTransport::Ssh {
            host: "h".to_string(),
            port: 22,
            user: None,
            identity_file: None,
            worker_cmd: "arbor-worker".to_string(),
            remote_root: "/r".to_string(),
        };
        assert_eq!(
            super::scope_for("/k", "Bio", &WorkerTransport::Local),
            JobScope::Class {
                root: "/k".to_string(),
                course: "Bio".to_string()
            }
        );
        assert_eq!(
            super::scope_for("/k", "Bio", &ssh),
            JobScope::Library {
                root: "/k".to_string()
            }
        );
    }

    #[test]
    fn every_job_command_is_registered_with_the_app() {
        // A command missing from the handler list builds fine and then fails at runtime with
        // "command not found", so check the list itself.
        let lib = include_str!("lib.rs");
        for command in [
            "commands::start_update",
            "commands::start_study_job",
            "commands::cancel_job",
            "commands::cancel_all_jobs",
            "commands::sync_now",
            "commands::sync_continue",
            "commands::sync_abort",
            "commands::sync_states",
        ] {
            assert!(lib.contains(&format!("{command},")), "{command} is not registered");
        }
    }

    #[test]
    fn the_old_single_cancel_command_is_gone() {
        // The old name of `cancel_all_jobs` was kept until the UI moved to `cancel_job`. The UI
        // has moved: neither the handler list nor commands.rs may carry it. The name is built
        // here so this file does not carry it either.
        let old = ["cancel", "update"].join("_");
        let lib = include_str!("lib.rs");
        let commands = include_str!("commands.rs");
        assert!(!lib.contains(&old), "lib.rs still registers {old}");
        assert!(
            !commands.contains(&format!("fn {old}")),
            "commands.rs still defines {old}"
        );
    }

    #[test]
    fn rename_lecture_blocked_while_a_job_runs() {
        assert!(super::rename_lecture_blocked(true).is_some());
        assert!(super::rename_lecture_blocked(false).is_none());
    }

    #[test]
    fn rename_lecture_argv_validates_and_trims() {
        let argv =
            super::build_rename_lecture_argv("/k", "Bio", "Bio/digests/a.md", "  New  ").unwrap();
        assert_eq!(
            argv,
            [
                "rename-lecture", "--root", "/k", "--course", "Bio", "--digest",
                "Bio/digests/a.md", "--title", "New"
            ]
        );
        assert!(super::build_rename_lecture_argv("/k", "../Bio", "a", "x").is_err());
        assert!(super::build_rename_lecture_argv("/k", "Bio", "a", "   ").is_err());
    }

    #[test]
    fn append_card_blocked_only_during_a_remote_job() {
        assert!(super::append_card_blocked(true, true).is_some());
        assert!(super::append_card_blocked(true, false).is_none());
        assert!(super::append_card_blocked(false, true).is_none());
        assert!(super::append_card_blocked(false, false).is_none());
    }

    fn block_on_cmd<T>(future: impl std::future::Future<Output = T>) -> T {
        tauri::async_runtime::block_on(future)
    }


    use super::*;
    use std::fs;
    use std::sync::MutexGuard;

    struct IsolatedGitIdentityGuard {
        _mutex: MutexGuard<'static, ()>,
        saved_home: Option<String>,
        saved_git_config_global: Option<String>,
        saved_git_config_nosystem: Option<String>,
        _temp_home: PathBuf,
        _temp_gitconfig: PathBuf,
    }

    fn restore_optional_env(key: &str, value: Option<String>) {
        match value {
            Some(v) => unsafe { std::env::set_var(key, v) },
            None => unsafe { std::env::remove_var(key) },
        }
    }

    impl IsolatedGitIdentityGuard {
        fn with_empty_identity() -> Self {
            // A test that failed while holding the lock must not fail every later one too.
            let mutex = crate::GIT_IDENTITY_TEST_LOCK
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let saved_home = std::env::var("HOME").ok();
            let saved_git_config_global = std::env::var("GIT_CONFIG_GLOBAL").ok();
            let saved_git_config_nosystem = std::env::var("GIT_CONFIG_NOSYSTEM").ok();

            let temp_home = temp_root("git-identity-home");
            let gitconfig_path = temp_home.join("gitconfig");
            fs::write(&gitconfig_path, "").unwrap();

            unsafe {
                std::env::set_var("HOME", &temp_home);
                std::env::set_var("GIT_CONFIG_GLOBAL", &gitconfig_path);
                std::env::set_var("GIT_CONFIG_NOSYSTEM", "1");
            }

            Self {
                _mutex: mutex,
                saved_home,
                saved_git_config_global,
                saved_git_config_nosystem,
                _temp_home: temp_home,
                _temp_gitconfig: gitconfig_path,
            }
        }

        fn with_global_email() -> Self {
            // A test that failed while holding the lock must not fail every later one too.
            let mutex = crate::GIT_IDENTITY_TEST_LOCK
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let saved_home = std::env::var("HOME").ok();
            let saved_git_config_global = std::env::var("GIT_CONFIG_GLOBAL").ok();
            let saved_git_config_nosystem = std::env::var("GIT_CONFIG_NOSYSTEM").ok();

            let temp_home = temp_root("git-identity-home");
            let gitconfig_path = temp_home.join("gitconfig");
            fs::write(
                &gitconfig_path,
                "[user]\n\temail = global-only@example.com\n\tname = Global Only\n",
            )
            .unwrap();

            unsafe {
                std::env::set_var("HOME", &temp_home);
                std::env::set_var("GIT_CONFIG_GLOBAL", &gitconfig_path);
                std::env::set_var("GIT_CONFIG_NOSYSTEM", "1");
            }

            Self {
                _mutex: mutex,
                saved_home,
                saved_git_config_global,
                saved_git_config_nosystem,
                _temp_home: temp_home,
                _temp_gitconfig: gitconfig_path,
            }
        }
    }

    impl Drop for IsolatedGitIdentityGuard {
        fn drop(&mut self) {
            restore_optional_env("HOME", self.saved_home.take());
            restore_optional_env("GIT_CONFIG_GLOBAL", self.saved_git_config_global.take());
            restore_optional_env("GIT_CONFIG_NOSYSTEM", self.saved_git_config_nosystem.take());
        }
    }

    #[test]
    fn skill_index_marks_installed_when_install_dir_exists() {
        let saved_xdg = std::env::var("XDG_DATA_HOME").ok();
        let data_home = temp_root("skill-index-installed");
        unsafe {
            std::env::set_var("XDG_DATA_HOME", &data_home);
        }
        let commit = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let install_dir = skill_install_dir("demo-skill", commit);
        fs::create_dir_all(&install_dir).unwrap();
        let mut index = serde_json::json!({
            "packages": [
                {"id": "demo-skill", "commit": commit, "name": "Demo"},
                {"id": "other-skill", "commit": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb", "name": "Other"}
            ]
        });
        annotate_skill_index_installed(&mut index);
        let packages = index["packages"].as_array().unwrap();
        assert_eq!(packages[0]["installed"], serde_json::Value::Bool(true));
        assert_eq!(packages[1]["installed"], serde_json::Value::Bool(false));
        restore_optional_env("XDG_DATA_HOME", saved_xdg);
    }

    fn temp_root(label: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "arbor-ks-{label}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&root).unwrap();
        root
    }

    #[test]
    fn knowledge_settings_enable_watch_by_default() {
        let ks = KnowledgeSettings::default();
        assert!(ks.watch_enabled);
        assert!(!ks.auto_update);
        assert!(!ks.auto_embed);
        assert!(!ks.delete_sources_after_digest);
        assert!(!ks.auto_generate.flashcards);
        assert!(!ks.auto_generate.quiz);
        assert!(!ks.sync_after_commit);
    }

    #[test]
    fn old_settings_with_auto_embed_still_load_and_drop_the_key() {
        let old: KnowledgeSettings =
            serde_json::from_str(r#"{"auto_embed": true, "auto_update": true}"#).unwrap();
        assert!(old.auto_embed);
        assert!(old.auto_update);
        let written = serde_json::to_value(&old).unwrap();
        assert!(written.get("auto_embed").is_none());
        assert_eq!(written["auto_update"], true);
    }

    #[test]
    fn empty_json_matches_struct_default() {
        let empty: KnowledgeSettings = serde_json::from_str("{}").unwrap();
        let default = KnowledgeSettings::default();
        assert_eq!(empty.watch_enabled, default.watch_enabled);
        assert_eq!(empty.auto_update, default.auto_update);
        assert_eq!(empty.auto_embed, default.auto_embed);
        assert_eq!(
            empty.delete_sources_after_digest,
            default.delete_sources_after_digest
        );
        assert_eq!(
            empty.auto_generate.flashcards,
            default.auto_generate.flashcards
        );
        assert_eq!(empty.auto_generate.quiz, default.auto_generate.quiz);
        assert_eq!(empty.sync_after_commit, default.sync_after_commit);
    }

    #[test]
    fn sync_after_commit_round_trips() {
        let settings: KnowledgeSettings =
            serde_json::from_str(r#"{"sync_after_commit":true}"#).unwrap();
        assert!(settings.sync_after_commit);
        let text = serde_json::to_string(&settings).unwrap();
        let again: KnowledgeSettings = serde_json::from_str(&text).unwrap();
        assert!(again.sync_after_commit);
    }

    #[test]
    fn nested_auto_generate_flashcards_is_loaded() {
        let settings: KnowledgeSettings =
            serde_json::from_str(r#"{"auto_generate":{"flashcards":true}}"#).unwrap();
        assert!(settings.auto_generate.flashcards);
    }

    #[test]
    fn nested_auto_generate_quiz_is_loaded() {
        let settings: KnowledgeSettings =
            serde_json::from_str(r#"{"auto_generate":{"quiz":true}}"#).unwrap();
        assert!(settings.auto_generate.quiz);
        assert!(!settings.auto_generate.flashcards);
    }

    #[test]
    fn missing_settings_file_enables_watch() {
        let root = temp_root("missing");
        let ks = block_on_cmd(get_knowledge_settings(root.to_string_lossy().into_owned())).unwrap();
        assert!(ks.watch_enabled);
        assert!(!ks.auto_update);
    }

    #[test]
    fn partial_settings_keep_watch_enabled() {
        let root = temp_root("partial");
        fs::create_dir_all(root.join(".arbor")).unwrap();
        fs::write(
            root.join(".arbor").join("settings.json"),
            r#"{"auto_update": true}"#,
        )
        .unwrap();
        let ks = block_on_cmd(get_knowledge_settings(root.to_string_lossy().into_owned())).unwrap();
        assert!(ks.watch_enabled);
        assert!(ks.auto_update);
    }

    #[test]
    fn explicit_watch_disabled_is_honored() {
        let root = temp_root("disabled");
        fs::create_dir_all(root.join(".arbor")).unwrap();
        fs::write(
            root.join(".arbor").join("settings.json"),
            r#"{"watch_enabled": false}"#,
        )
        .unwrap();
        let ks = block_on_cmd(get_knowledge_settings(root.to_string_lossy().into_owned())).unwrap();
        assert!(!ks.watch_enabled);
    }

    #[test]
    fn study_json_reads_artifacts_and_rejects_traversal() {
        let root = temp_root("study-json");
        let study = root.join("Biology").join("study");
        fs::create_dir_all(&study).unwrap();
        fs::write(
            study.join("flashcards.json"),
            r#"{"schema_version":1,"course":"Biology","cards":[]}"#,
        )
        .unwrap();

        let value = block_on_cmd(read_study_json(
            root.to_string_lossy().into_owned(),
            "Biology".into(),
            "flashcards.json".into(),
        ))
        .unwrap();

        assert_eq!(value["course"], "Biology");
        assert!(block_on_cmd(read_study_json(
            root.to_string_lossy().into_owned(),
            "Biology".into(),
            "../course.md".into(),
        ))
        .is_err());
    }

    #[test]
    fn study_progress_argv_due_and_weak() {
        assert_eq!(
            build_study_progress_argv("/root", "Bio", "due", None, None, None, None, None).unwrap(),
            vec![
                "study-progress",
                "--root",
                "/root",
                "--course",
                "Bio",
                "due",
            ]
            .into_iter()
            .map(str::to_string)
            .collect::<Vec<_>>()
        );
        assert_eq!(
            build_study_progress_argv("/root", "Bio", "weak", None, None, None, None, None).unwrap()[5],
            "weak"
        );
        assert_eq!(
            build_study_progress_argv("/root", "Bio", "recommend", None, None, None, None, None)
                .unwrap()[5],
            "recommend"
        );
        assert_eq!(
            build_study_progress_argv("/root", "Bio", "overview", None, None, None, None, None)
                .unwrap()[5],
            "overview"
        );
        assert_eq!(
            build_study_progress_argv("/root", "Bio", "stats", None, None, None, None, None).unwrap(),
            vec![
                "study-progress",
                "--root",
                "/root",
                "--course",
                "Bio",
                "stats",
            ]
            .into_iter()
            .map(str::to_string)
            .collect::<Vec<_>>()
        );
        assert_eq!(
            build_study_progress_argv(
                "/root",
                "Bio",
                "digest-stats",
                None,
                None,
                None,
                None,
                None,
            )
            .unwrap(),
            vec![
                "study-progress",
                "--root",
                "/root",
                "--course",
                "Bio",
                "digest-stats",
            ]
            .into_iter()
            .map(str::to_string)
            .collect::<Vec<_>>()
        );
    }

    #[test]
    fn study_today_argv_builds() {
        assert_eq!(
            build_study_today_argv("/root", None),
            vec![
                "study-today".to_string(),
                "--root".to_string(),
                "/root".to_string(),
            ]
        );
        assert_eq!(
            build_study_today_argv("/root", Some("2026-11-10T12:00:00Z")),
            vec![
                "study-today".to_string(),
                "--root".to_string(),
                "/root".to_string(),
                "--now".to_string(),
                "2026-11-10T12:00:00Z".to_string(),
            ]
        );
    }

    #[test]
    fn study_plan_argv_builds_and_validates() {
        assert_eq!(
            build_study_plan_argv("/root", "Bio", "codex", "gpt-5", None).unwrap(),
            vec![
                "study-plan",
                "--root",
                "/root",
                "--course",
                "Bio",
                "--provider",
                "codex",
                "--model",
                "gpt-5",
            ]
            .into_iter()
            .map(str::to_string)
            .collect::<Vec<_>>()
        );
        assert_eq!(
            build_study_plan_argv("/root", "Bio", "codex", "gpt-5", Some(" 2026-12-01 "))
                .unwrap()
                .last()
                .map(String::as_str),
            Some("2026-12-01")
        );
        assert!(build_study_plan_argv("/r", "C", "codex", "  ", None).is_err());
        assert!(build_study_plan_argv("/r", "C", "codex", "m", Some("bad")).is_err());
    }

    #[test]
    fn study_plan_toggle_argv_builds_and_validates() {
        assert_eq!(
            build_study_plan_toggle_argv("/root", "Bio", "0a1b2c3d4e", true).unwrap(),
            vec![
                "study-plan",
                "--root",
                "/root",
                "--course",
                "Bio",
                "toggle",
                "--task",
                "0a1b2c3d4e",
                "--done",
                "true",
            ]
            .into_iter()
            .map(str::to_string)
            .collect::<Vec<_>>()
        );
        assert_eq!(
            build_study_plan_toggle_argv("/root", "Bio", "0a1b2c3d4e", false)
                .unwrap()
                .last()
                .map(String::as_str),
            Some("false")
        );
        assert!(build_study_plan_toggle_argv("/r", "Bio", "short", true).is_err());
        assert!(build_study_plan_toggle_argv("/r", "Bio", "ZZZZZZZZZZ", true).is_err());
        assert!(build_study_plan_toggle_argv("/r", "../x", "0a1b2c3d4e", true).is_err());
        assert!(build_study_plan_toggle_argv("/r", "Local", "0a1b2c3d4e", true).is_err());
    }

    #[test]
    fn study_plan_status_argv_builds_and_validates() {
        assert_eq!(
            build_study_plan_status_argv("/root", "Bio").unwrap(),
            vec!["study-plan", "--root", "/root", "--course", "Bio", "status"]
                .into_iter()
                .map(str::to_string)
                .collect::<Vec<_>>()
        );
        assert!(build_study_plan_status_argv("/r", "").is_err());
        assert!(build_study_plan_status_argv("/r", "a/b").is_err());
    }

    #[test]
    fn append_card_argv_builds_and_validates() {
        assert_eq!(
            build_append_card_argv(
                "/root",
                "Bio",
                "Q?",
                "A",
                "digests/a.md",
                None,
                None,
            )
            .unwrap(),
            vec![
                "append-card",
                "--root",
                "/root",
                "--course",
                "Bio",
                "--front",
                "Q?",
                "--back",
                "A",
                "--digest",
                "digests/a.md",
            ]
            .into_iter()
            .map(str::to_string)
            .collect::<Vec<_>>()
        );
        assert_eq!(
            build_append_card_argv(
                "/root",
                "Bio",
                "Q",
                "A",
                "digests/a.md",
                Some(" Cells "),
                Some(" 4-5 "),
            )
            .unwrap(),
            vec![
                "append-card",
                "--root",
                "/root",
                "--course",
                "Bio",
                "--front",
                "Q",
                "--back",
                "A",
                "--digest",
                "digests/a.md",
                "--heading",
                "Cells",
                "--page",
                "4-5",
            ]
            .into_iter()
            .map(str::to_string)
            .collect::<Vec<_>>()
        );
        assert!(build_append_card_argv("/r", "C", " ", "A", "d.md", None, None).is_err());
        assert!(build_append_card_argv("/r", "C", "Q", "", "d.md", None, None).is_err());
        assert!(build_append_card_argv("/r", "C", "Q", "A", "  ", None, None).is_err());
    }

    #[test]
    fn study_progress_argv_grade_and_quiz() {
        assert_eq!(
            build_study_progress_argv(
                "/root",
                "Bio",
                "grade",
                Some("fc_1"),
                Some("mastered"),
                Some("digests/a.md"),
                Some("Cells"),
                Some("wid-1"),
            )
            .unwrap(),
            vec![
                "study-progress",
                "--root",
                "/root",
                "--course",
                "Bio",
                "grade",
                "--id",
                "fc_1",
                "--result",
                "mastered",
                "--digest",
                "digests/a.md",
                "--heading",
                "Cells",
                "--write-id",
                "wid-1",
            ]
            .into_iter()
            .map(str::to_string)
            .collect::<Vec<_>>()
        );
        assert_eq!(
            build_study_progress_argv(
                "/root",
                "Bio",
                "quiz",
                Some("q_1"),
                Some("wrong"),
                None,
                None,
                None,
            )
            .unwrap(),
            vec![
                "study-progress",
                "--root",
                "/root",
                "--course",
                "Bio",
                "quiz",
                "--id",
                "q_1",
                "--result",
                "wrong",
                "--heading",
                "",
            ]
            .into_iter()
            .map(str::to_string)
            .collect::<Vec<_>>()
        );
        assert!(build_study_progress_argv("/r", "C", "nope", None, None, None, None, None).is_err());
        assert!(build_study_progress_argv("/r", "C", "grade", None, Some("x"), None, None, None).is_err());
        assert!(build_study_progress_argv("/r", "C", "grade", Some("id"), None, None, None, None).is_err());
    }

    #[test]
    fn flashcard_progress_defaults_empty_and_round_trips() {
        let _guard = IsolatedGitIdentityGuard::with_empty_identity();
        let root = temp_root("progress");
        let root_string = root.to_string_lossy().into_owned();
        let empty = block_on_cmd(read_flashcard_progress(root_string.clone(), "Biology".into())).unwrap();
        assert_eq!(empty, serde_json::json!({}));

        let progress = serde_json::json!({
            "fc_12345678": {"seen": 2, "correct": 1, "wrong": 0}
        });
        block_on_cmd(write_flashcard_progress(root_string.clone(), "Biology".into(), progress.clone())).unwrap();

        assert_eq!(
            block_on_cmd(read_flashcard_progress(root_string, "Biology".into())).unwrap(),
            progress
        );
        assert!(root
            .join(".arbor")
            .join("users")
            .join("arbor@localhost")
            .join("local")
            .join("Biology.flashcards.json")
            .is_file());
    }

    #[test]
    fn quiz_progress_defaults_empty_and_round_trips() {
        let _guard = IsolatedGitIdentityGuard::with_empty_identity();
        let root = temp_root("quiz-progress");
        let root_string = root.to_string_lossy().into_owned();
        let empty = block_on_cmd(read_quiz_progress(root_string.clone(), "Biology".into())).unwrap();
        assert_eq!(empty, serde_json::json!({}));

        let progress = serde_json::json!({
            "q_12345678": {"seen": 2, "correct": 1, "wrong": 0}
        });
        block_on_cmd(write_quiz_progress(root_string.clone(), "Biology".into(), progress.clone())).unwrap();

        assert_eq!(
            block_on_cmd(read_quiz_progress(root_string, "Biology".into())).unwrap(),
            progress
        );
        assert!(root
            .join(".arbor")
            .join("users")
            .join("arbor@localhost")
            .join("local")
            .join("Biology.quiz.json")
            .is_file());
    }

    #[test]
    fn git_user_dirname_uses_effective_global_email() {
        let _guard = IsolatedGitIdentityGuard::with_global_email();

        let root = temp_root("git-user-global-email");
        let root_str = root.to_string_lossy().into_owned();
        let status = Command::new("git")
            .args(["-C", &root_str, "init"])
            .status()
            .expect("git init");
        assert!(status.success());

        let dirname = git_user_dirname(&root_str).unwrap();
        assert_eq!(dirname, "global-only@example.com");
    }

    #[test]
    fn study_artifact_stale_compares_sorted_raw_digest_bytes() {
        let root = temp_root("stale");
        let course = root.join("Biology");
        fs::create_dir_all(course.join("digests")).unwrap();
        fs::create_dir_all(course.join("study")).unwrap();
        fs::write(course.join("digests").join("b.md"), b"second").unwrap();
        fs::write(course.join("digests").join("a.md"), b"first").unwrap();
        fs::write(
            course.join("study").join("manifest.json"),
            r#"{
                "version": 1,
                "artifacts": {
                    "flashcards": {
                        "file": "flashcards.json",
                        "content_sha256": "da83f63e1a473003712c18f5afc5a79044221943d1083c7c5a7ac7236d85e8d2",
                        "generated_at": "2026-08-23T00:00:00Z"
                    }
                }
            }"#,
        )
        .unwrap();
        let root_string = root.to_string_lossy().into_owned();

        assert!(
            !block_on_cmd(study_artifact_stale(
                root_string.clone(),
                "Biology".into(),
                "flashcards".into(),
            ))
            .unwrap()
        );

        fs::write(course.join("digests").join("b.md"), b"changed").unwrap();
        assert!(block_on_cmd(study_artifact_stale(
            root_string,
            "Biology".into(),
            "flashcards".into(),
        ))
        .unwrap());
    }

    #[test]
    fn list_digests_uses_h1_title_and_filename_date() {
        let root = temp_root("digest-title");
        let digests = root.join("Biology").join("digests");
        fs::create_dir_all(&digests).unwrap();
        fs::write(
            digests.join("2026-08-12.md"),
            "<!-- arbor-pages:1-4 -->\n# Glycolysis net yield\n## Overview\nNotes.\n",
        )
        .unwrap();

        let listed = block_on_cmd(list_digests(root.to_string_lossy().into_owned(), "Biology".into())).unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].title, "Glycolysis net yield");
        assert_eq!(listed[0].date, "2026-08-12");
        assert_eq!(listed[0].path, "Biology/digests/2026-08-12.md");
        assert!(listed[0].unit.is_none());
        assert!(listed[0].source_path.is_none());
    }

    #[test]
    fn list_digests_unit_from_manifest_paths() {
        let root = temp_root("digest-unit");
        let bio = root.join("Bio");
        let digests = bio.join("digests");
        fs::create_dir_all(&digests).unwrap();
        fs::write(digests.join("intro.md"), b"# Intro\n").unwrap();
        fs::write(digests.join("unit-2.md"), b"# Unit 2\n").unwrap();
        let manifest = serde_json::json!({
            "version": 2,
            "records": [
                {
                    "source_path": "Bio/intro.pdf",
                    "digest_file": "digests/intro.md",
                },
                {
                    "source_path": "Bio/Unit 2/lec.pdf",
                    "digest_file": "digests/unit-2.md",
                }
            ]
        });
        fs::write(
            bio.join("arbor-course.json"),
            serde_json::to_vec(&manifest).unwrap(),
        )
        .unwrap();

        let listed =
            block_on_cmd(list_digests(root.to_string_lossy().into_owned(), "Bio".into())).unwrap();
        let by_path: HashMap<_, _> = listed
            .iter()
            .map(|d| (d.path.as_str(), d))
            .collect();
        let intro = by_path.get("Bio/digests/intro.md").unwrap();
        assert_eq!(intro.unit, None);
        assert_eq!(intro.source_path.as_deref(), Some("Bio/intro.pdf"));
        let unit2 = by_path.get("Bio/digests/unit-2.md").unwrap();
        assert_eq!(unit2.unit.as_deref(), Some("Unit 2"));
        assert_eq!(unit2.source_path.as_deref(), Some("Bio/Unit 2/lec.pdf"));
    }

    #[test]
    fn list_digests_units_override_wins() {
        let root = temp_root("digest-override");
        let arbor = root.join(".arbor");
        fs::create_dir_all(&arbor).unwrap();
        let courses = serde_json::json!({
            "version": 1,
            "courses": {
                "Bio": {
                    "units": {
                        "digests/unit-2.md": "Custom"
                    }
                }
            }
        });
        fs::write(arbor.join("courses.json"), serde_json::to_vec(&courses).unwrap()).unwrap();

        let bio = root.join("Bio");
        let digests = bio.join("digests");
        fs::create_dir_all(&digests).unwrap();
        fs::write(digests.join("unit-2.md"), b"# Unit 2\n").unwrap();
        let manifest = serde_json::json!({
            "version": 2,
            "records": [{
                "source_path": "Bio/Unit 2/lec.pdf",
                "digest_file": "digests/unit-2.md",
            }]
        });
        fs::write(
            bio.join("arbor-course.json"),
            serde_json::to_vec(&manifest).unwrap(),
        )
        .unwrap();

        let listed =
            block_on_cmd(list_digests(root.to_string_lossy().into_owned(), "Bio".into())).unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].unit.as_deref(), Some("Custom"));
    }

    #[test]
    fn list_digests_missing_manifest_returns_nulls() {
        let root = temp_root("digest-no-manifest");
        let digests = root.join("Bio").join("digests");
        fs::create_dir_all(&digests).unwrap();
        fs::write(digests.join("solo.md"), b"# Solo\n").unwrap();
        let listed =
            block_on_cmd(list_digests(root.to_string_lossy().into_owned(), "Bio".into())).unwrap();
        assert_eq!(listed.len(), 1);
        assert!(listed[0].unit.is_none());
        assert!(listed[0].source_path.is_none());
    }

    #[test]
    fn list_courses_skips_cache_and_dot_dirs() {
        let root = temp_root("list-courses");
        fs::create_dir(root.join("Biology")).unwrap();
        fs::create_dir(root.join("Organic Chem")).unwrap();
        fs::create_dir(root.join("_arbor_cache")).unwrap();
        if !root.join("_ARBOR_CACHE").exists() {
            fs::create_dir(root.join("_ARBOR_CACHE")).unwrap();
        }
        fs::create_dir(root.join(".arbor")).unwrap();
        fs::create_dir(root.join(".git")).unwrap();
        fs::create_dir(root.join("study")).unwrap();
        fs::create_dir(root.join("digests")).unwrap();
        fs::write(root.join("notes.md"), b"# not a course\n").unwrap();

        let listed = block_on_cmd(list_courses(root.to_string_lossy().into_owned())).unwrap();
        assert_eq!(listed, vec!["Biology", "Organic Chem"]);
    }

    #[cfg(unix)]
    #[test]
    fn list_courses_skips_symlinked_directories() {
        let root = temp_root("list-courses-symlinks");
        let outside = temp_root("list-courses-symlink-target");
        fs::create_dir(root.join("Biology")).unwrap();
        std::os::unix::fs::symlink(root.join("Biology"), root.join("LinkInside")).unwrap();
        std::os::unix::fs::symlink(&outside, root.join("LinkOutside")).unwrap();
        std::os::unix::fs::symlink(root.join("missing"), root.join("Broken")).unwrap();

        let listed = block_on_cmd(list_courses(root.to_string_lossy().into_owned())).unwrap();
        assert_eq!(listed, vec!["Biology"]);
    }

    #[test]
    fn list_courses_still_lists_existing_chat_and_local_folders() {
        let root = temp_root("list-courses-chat-local");
        fs::create_dir(root.join("Biology")).unwrap();
        fs::create_dir(root.join("Chat")).unwrap();
        fs::create_dir(root.join("Local")).unwrap();

        let listed = block_on_cmd(list_courses(root.to_string_lossy().into_owned())).unwrap();
        assert_eq!(listed, vec!["Biology", "Chat", "Local"]);

        let root_string = root.to_string_lossy().into_owned();
        for name in ["Chat", "chat", "Local", "local"] {
            let err = block_on_cmd(create_course(root_string.clone(), name.into())).unwrap_err();
            assert!(err.contains("reserved"), "{name}: {err}");
        }
    }

    #[test]
    fn create_course_makes_a_folder_and_rejects_invalid_names() {
        let root = temp_root("create-course");
        let root_string = root.to_string_lossy().into_owned();
        let name =
            block_on_cmd(create_course(root_string.clone(), " Organic Chem ".into())).unwrap();
        assert_eq!(name, "Organic Chem");
        assert!(root.join("Organic Chem").is_dir());

        assert_eq!(
            block_on_cmd(create_course(root_string.clone(), "Organic Chem".into())).unwrap_err(),
            "A class named Organic Chem already exists"
        );
        assert_eq!(
            block_on_cmd(create_course(root_string.clone(), "../x".into())).unwrap_err(),
            "Invalid course name"
        );
        assert_eq!(
            block_on_cmd(create_course(root_string.clone(), " ".into())).unwrap_err(),
            "Class name cannot be empty"
        );

        for reserved in [
            "study",
            "digests",
            "_arbor_cache",
            "_ARBOR_CACHE",
            ".private",
            "local",
            "Local",
            "chat",
            "CHAT",
        ] {
            let error = block_on_cmd(create_course(root_string.clone(), reserved.into())).unwrap_err();
            assert!(error.contains("reserved"), "{error}");
            assert!(error.contains(reserved), "{error}");
        }
    }

    #[test]
    fn read_markdown_rejects_absolute_path() {
        let root = temp_root("md-abs");
        let err =
            block_on_cmd(read_markdown(root.to_string_lossy().into_owned(), "/etc/passwd".into())).unwrap_err();
        assert_eq!(err, "Invalid path");
    }

    #[test]
    fn read_markdown_rejects_parent_segments() {
        let root = temp_root("md-dotdot");
        let err = block_on_cmd(read_markdown(
            root.to_string_lossy().into_owned(),
            "Biology/../../etc/passwd".into(),
        ))
        .unwrap_err();
        assert_eq!(err, "Invalid path");
    }

    #[cfg(unix)]
    #[test]
    fn read_markdown_rejects_symlink_escape() {
        let root = temp_root("md-link");
        let outside = temp_root("md-outside");
        let secret = outside.join("secret.md");
        fs::write(&secret, "secret").unwrap();
        std::os::unix::fs::symlink(&secret, root.join("leak.md")).unwrap();
        let err = block_on_cmd(read_markdown(root.to_string_lossy().into_owned(), "leak.md".into())).unwrap_err();
        assert_eq!(err, "Invalid path");
    }

    #[test]
    fn read_markdown_reads_nested_file() {
        let root = temp_root("md-ok");
        let dir = root.join("Biology").join("digests");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("note.md"), "hello").unwrap();
        let text = block_on_cmd(read_markdown(
            root.to_string_lossy().into_owned(),
            "Biology/digests/note.md".into(),
        ))
        .unwrap();
        assert_eq!(text, "hello");
        let missing = block_on_cmd(read_markdown(
            root.to_string_lossy().into_owned(),
            "Biology/digests/missing.md".into(),
        ))
        .unwrap_err();
        assert_eq!(missing, "File not found: Biology/digests/missing.md");
    }

    #[test]
    fn kill_and_reap_child_terminates_running_process() {
        let mut child = Command::new("sleep")
            .arg("600")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn sleep");
        kill_and_reap_child(&mut child);
        assert!(child.try_wait().unwrap().is_some());
    }

    #[test]
    fn validate_chat_mode_rejects_quiz() {
        assert!(validate_chat_mode("ask").is_ok());
        assert!(validate_chat_mode("explain").is_ok());
        assert!(validate_chat_mode("quiz").is_err());
    }

    #[test]
    fn chat_worker_stdin_has_required_keys_without_write_paths() {
        let payload = chat_worker_stdin_payload(
            "/knowledge",
            "Biology",
            "What is DNA?",
            "ask",
            "fake",
            "fake-model",
            &[serde_json::json!({"role": "user", "content": "Hi"})],
            None,
            None,
        );
        assert_eq!(payload["root"], "/knowledge");
        assert_eq!(payload["course"], "Biology");
        assert_eq!(payload["question"], "What is DNA?");
        assert_eq!(payload["mode"], "ask");
        assert_eq!(payload["provider"], "fake");
        assert_eq!(payload["model"], "fake-model");
        assert!(payload.get("budget_chars").is_none());
        let text = payload.to_string();
        assert!(!text.contains("plan"));
        assert!(!text.contains(".arbor/chat"));
    }

    #[test]
    fn chat_worker_stdin_library_scope_sends_no_course() {
        let payload = chat_worker_stdin_payload(
            "/knowledge",
            LIBRARY_CHAT_SCOPE,
            "What do my classes cover?",
            "ask",
            "fake",
            "fake-model",
            &[],
            None,
            None,
        );
        assert!(payload["course"].is_null());
        assert_eq!(payload["question"], "What do my classes cover?");
    }

    #[test]
    fn library_chat_scope_is_a_valid_chat_course_but_no_class_name() {
        assert!(validate_chat_course(LIBRARY_CHAT_SCOPE).is_ok());
        assert!(!is_course_dir_name(LIBRARY_CHAT_SCOPE));
        assert!(validate_chat_course("..").is_err());
        assert!(validate_chat_course("chat").is_err());
    }

    #[test]
    fn library_chat_scope_refuses_lectures_and_passages() {
        let lectures = ["Bio/digests/intro.md".to_string()];
        assert!(validate_library_chat_scope(LIBRARY_CHAT_SCOPE, None, false).is_ok());
        assert!(validate_library_chat_scope(LIBRARY_CHAT_SCOPE, Some(&[]), false).is_ok());
        assert!(validate_library_chat_scope(LIBRARY_CHAT_SCOPE, Some(&lectures), false).is_err());
        assert!(validate_library_chat_scope(LIBRARY_CHAT_SCOPE, None, true).is_err());
        assert!(validate_library_chat_scope("Bio", Some(&lectures), true).is_ok());
    }

    #[test]
    fn chat_worker_stdin_scoped_includes_digests_and_focus() {
        let payload = chat_worker_stdin_payload(
            "/knowledge",
            "Bio",
            "What is ATP?",
            "ask",
            "fake",
            "fake-model",
            &[],
            Some(&["Bio/digests/intro.md".to_string()]),
            Some(&ChatFocusPayload {
                digest: "Bio/digests/intro.md".to_string(),
                heading: Some("Intro".to_string()),
                text: "  passage text  ".to_string(),
            }),
        );
        assert_eq!(payload["digests"], serde_json::json!(["Bio/digests/intro.md"]));
        assert_eq!(payload["focus"]["digest"], "Bio/digests/intro.md");
        assert_eq!(payload["focus"]["text"], "passage text");
        assert_eq!(payload["focus"]["heading"], "Intro");
    }

    #[test]
    fn chat_worker_stdin_unscoped_omits_scope_keys() {
        let unscoped = chat_worker_stdin_payload(
            "/knowledge",
            "Biology",
            "What is DNA?",
            "ask",
            "fake",
            "fake-model",
            &[],
            None,
            None,
        );
        assert!(unscoped.get("digests").is_none());
        assert!(unscoped.get("focus").is_none());
        let legacy = serde_json::json!({
            "root": "/knowledge",
            "course": "Biology",
            "question": "What is DNA?",
            "mode": "ask",
            "provider": "fake",
            "model": "fake-model",
            "history": [],
        });
        assert_eq!(unscoped, legacy);
    }

    #[test]
    fn chat_worker_stdin_focus_passes_text_over_4000_uncapped() {
        let long = "a".repeat(5000);
        let payload = chat_worker_stdin_payload(
            "/knowledge",
            "Bio",
            "What is ATP?",
            "ask",
            "fake",
            "fake-model",
            &[],
            None,
            Some(&ChatFocusPayload {
                digest: "Bio/digests/intro.md".to_string(),
                heading: None,
                text: long.clone(),
            }),
        );
        assert_eq!(payload["focus"]["text"], long);
    }

    #[test]
    fn validate_chat_focus_text_rejects_absurd_size() {
        let huge = "x".repeat(100_001);
        assert!(validate_chat_focus_text(&huge).is_err());
        assert!(validate_chat_focus_text(&"x".repeat(100_000)).is_ok());
    }

    // ---- import choices (RFC I1, I6, D3, D16, D23) ----------------------------------------

    use std::time::Duration;

    /// SHA-256 of the bytes `%PDF-v1`, from `sha256sum`: not computed with the code under test.
    const HASH_V1: &str = "b1b3d161cf83ac2e3293b05caf711698275abd07ee933e4e2a38be95e9e695bf";
    /// SHA-256 of the bytes `%PDF-old`.
    const HASH_OLD: &str = "16ff3831be647eb8252881b0d99702926a179a545de258ac803afe794c3196ac";
    const JOB_RUNNING: &str = "A job is running in this class. Try again when it finishes.";
    const FLAGS_FAILED: &str = "Couldn't update the library's flags. Try again.";

    /// A file to import: written under `<root>/inbox/<name>`, the path returned.
    fn inbox_file(root: &Path, name: &str, bytes: &[u8]) -> String {
        let inbox = root.join("inbox");
        fs::create_dir_all(&inbox).unwrap();
        let path = inbox.join(name);
        fs::write(&path, bytes).unwrap();
        path.to_string_lossy().into_owned()
    }

    fn write_course_manifest(root: &Path, course: &str, manifest: serde_json::Value) {
        fs::write(
            root.join(course).join("arbor-course.json"),
            serde_json::to_vec_pretty(&manifest).unwrap(),
        )
        .unwrap();
    }

    /// SHA-256 of the bytes `%PDF-v2`, from `sha256sum`.
    const HASH_V2: &str = "1dc4ae9d516c93b8b424f6dfa6c405c5027bf69fc04437beae0818b5541bbe54";

    /// The manifest of a class whose `lecture.pdf` was digested into `digests/d.md` from the
    /// bytes with this hash: the source with its hash and a record, as the worker writes them.
    fn digested_manifest(hash: &str) -> serde_json::Value {
        serde_json::json!({
            "version": 2,
            "records": [{
                "source_path": "Biology/lecture.pdf",
                "source_hash": hash,
                "digest_file": "digests/d.md",
            }],
            "sources": {
                "Biology/lecture.pdf": {
                    "source_hash": hash,
                    "page_count": 3,
                    "fingerprint_kind": "pdf_image",
                    "page_fingerprints": ["a", "b", "c"],
                    "updated_at": "2026-01-01T00:00:00Z",
                }
            },
            "lectures": {
                "digests/d.md": {
                    "digest_sha": "x",
                    "parts": [{"start": 1, "end": 3, "file": "parts/d/p1-3.md", "kind": "digest"}],
                }
            },
        })
    }

    /// A class with `lecture.pdf` (bytes `%PDF-v1`) digested into `digests/d.md`.
    fn digested_library(label: &str) -> PathBuf {
        let root = temp_root(label);
        let course = root.join("Biology");
        fs::create_dir_all(course.join("digests")).unwrap();
        fs::write(course.join("lecture.pdf"), b"%PDF-v1").unwrap();
        fs::write(course.join("digests").join("d.md"), b"# Cells\n").unwrap();
        write_course_manifest(&root, "Biology", digested_manifest(HASH_V1));
        root
    }

    fn run_import_with(
        root: &Path,
        course: &str,
        sub: Option<&str>,
        picks: &[&str],
        choices: &[(&str, &str)],
        busy: bool,
        remote: bool,
    ) -> Result<Vec<String>, String> {
        let is_busy = move || busy;
        let env = ImportEnv {
            remote,
            class_busy: &is_busy,
            repo_lock_timeout: Duration::from_secs(2),
            flags_lock_timeout: Duration::from_millis(200),
        };
        let choices = choices
            .iter()
            .map(|(path, choice)| (path.to_string(), choice.to_string()))
            .collect();
        import_sources_in(
            root.to_str().unwrap(),
            course,
            picks.iter().map(|p| p.to_string()).collect(),
            sub,
            &choices,
            &env,
        )
    }

    fn run_import(
        root: &Path,
        course: &str,
        picks: &[&str],
        sub: Option<&str>,
    ) -> Result<Vec<String>, String> {
        run_import_with(root, course, sub, picks, &[], false, false)
    }

    fn choose(
        root: &Path,
        pick: &str,
        choice: &str,
    ) -> Result<Vec<String>, String> {
        run_import_with(root, "Biology", None, &[pick], &[(pick, choice)], false, false)
    }

    fn flags_of(root: &Path, source: &str) -> source_flags::SourceFlags {
        source_flags::read_flags(root.to_str().unwrap(), source)
    }

    fn only(f: impl FnOnce(&mut source_flags::SourceFlags)) -> source_flags::SourceFlags {
        let mut flags = source_flags::SourceFlags::default();
        f(&mut flags);
        flags
    }

    fn no_flags() -> source_flags::SourceFlags {
        source_flags::SourceFlags::default()
    }

    #[test]
    fn import_sources_subfolder_rejects_missing_class_before_mkdir() {
        let _id = IsolatedGitIdentityGuard::with_global_email();
        let root = temp_root("import-no-class");
        let src = inbox_file(&root, "lecture.pdf", b"%PDF");
        for bad_sub in ["Unit 2", "study"] {
            let err = run_import(&root, "NoSuch", &[&src], Some(bad_sub)).unwrap_err();
            assert!(err.contains("Class not found"), "{err}");
            assert!(!root.join("NoSuch").exists());
        }
    }

    #[test]
    fn import_sources_subfolder_copies_and_validates() {
        let _id = IsolatedGitIdentityGuard::with_global_email();
        let root = temp_root("import-sub");
        let course = root.join("Biology");
        fs::create_dir_all(&course).unwrap();
        let src = inbox_file(&root, "lecture.pdf", b"%PDF");

        let imported = run_import(&root, "Biology", &[&src], Some("Unit 2")).unwrap();
        assert_eq!(imported, vec!["lecture.pdf"]);
        assert!(course.join("Unit 2").join("lecture.pdf").is_file());

        for bad in ["../x", "a/b", ".hidden", "study"] {
            let err = run_import(&root, "Biology", &[&src], Some(bad)).unwrap_err();
            assert!(!err.is_empty(), "expected error for {bad}");
        }
    }

    #[test]
    fn import_sources_copies_supported_files_and_keeps_both_when_the_name_is_on_disk() {
        let _id = IsolatedGitIdentityGuard::with_global_email();
        let root = temp_root("import");
        let course = root.join("Biology");
        fs::create_dir_all(&course).unwrap();
        let first = inbox_file(&root, "lecture.pdf", b"%PDF");

        let imported = run_import(&root, "Biology", &[&first], None).unwrap();
        assert_eq!(imported, vec!["lecture.pdf"]);
        assert!(course.join("lecture.pdf").is_file());
        assert_eq!(flags_of(&root, "Biology/lecture.pdf"), no_flags());

        // No manifest: the file on disk is a clash (`not_digested`), and with no choice the
        // new file is kept as a second one.
        let first = inbox_file(&root, "lecture.pdf", b"%PDF-v2");
        let again = run_import(&root, "Biology", &[&first], None).unwrap();
        assert_eq!(again, vec!["lecture-2.pdf"]);
        assert_eq!(fs::read(course.join("lecture.pdf")).unwrap(), b"%PDF");
        assert_eq!(fs::read(course.join("lecture-2.pdf")).unwrap(), b"%PDF-v2");
        assert_eq!(
            flags_of(&root, "Biology/lecture-2.pdf"),
            only(|f| f.auto_name = true)
        );
        assert_eq!(flags_of(&root, "Biology/lecture.pdf"), no_flags());

        let txt = inbox_file(&root, "notes.txt", b"text");
        assert!(run_import(&root, "Biology", &[&txt], None).is_err());
    }

    #[test]
    fn import_sources_keeps_both_when_an_undigested_file_with_the_name_exists() {
        let _id = IsolatedGitIdentityGuard::with_global_email();
        let root = temp_root("import-keep-both");
        let course = root.join("Clin Med 2");
        fs::create_dir_all(&course).unwrap();
        fs::write(course.join("Clin Med 1.pdf"), b"%PDF-old").unwrap();
        let incoming = inbox_file(&root, "Clin Med 1.pdf", b"%PDF-new");

        let imported = run_import(&root, "Clin Med 2", &[&incoming], None).unwrap();

        assert_eq!(imported, vec!["Clin Med 1-2.pdf"]);
        assert_eq!(fs::read(course.join("Clin Med 1.pdf")).unwrap(), b"%PDF-old");
        assert_eq!(fs::read(course.join("Clin Med 1-2.pdf")).unwrap(), b"%PDF-new");
    }

    #[test]
    fn import_sources_skips_copy_when_file_already_in_course() {
        let _id = IsolatedGitIdentityGuard::with_global_email();
        let root = temp_root("import-inplace");
        let course = root.join("Clin Med 2");
        fs::create_dir_all(&course).unwrap();
        let existing = course.join("Clin Med 1.pdf");
        fs::write(&existing, b"%PDF-existing").unwrap();

        let imported = run_import(
            &root,
            "Clin Med 2",
            &[&existing.to_string_lossy()],
            None,
        )
        .unwrap();

        assert_eq!(imported, vec!["Clin Med 1.pdf"]);
        assert_eq!(fs::read(&existing).unwrap(), b"%PDF-existing");
        assert!(!course.join("Clin Med 1-2.pdf").exists());
    }

    #[test]
    fn import_sources_skips_nested_file_already_in_course() {
        let _id = IsolatedGitIdentityGuard::with_global_email();
        let root = temp_root("import-nested");
        let course = root.join("Biology");
        let nested = course.join("inbox");
        fs::create_dir_all(&nested).unwrap();
        let existing = nested.join("lecture.pdf");
        fs::write(&existing, b"%PDF-nested").unwrap();

        let imported =
            run_import(&root, "Biology", &[&existing.to_string_lossy()], None).unwrap();

        assert_eq!(imported, vec!["lecture.pdf"]);
        assert!(!course.join("lecture.pdf").exists());
        assert_eq!(fs::read(&existing).unwrap(), b"%PDF-nested");
    }

    #[test]
    fn import_sources_unique_names_only_for_same_batch() {
        let _id = IsolatedGitIdentityGuard::with_global_email();
        let root = temp_root("import-batch");
        let course = root.join("Biology");
        fs::create_dir_all(&course).unwrap();
        let a = inbox_file(&root.join("a"), "lecture.pdf", b"%PDF-a");
        let b = inbox_file(&root.join("b"), "lecture.pdf", b"%PDF-b");

        let imported = run_import(&root, "Biology", &[&a, &b], None).unwrap();

        assert_eq!(imported, vec!["lecture.pdf", "lecture-2.pdf"]);
        assert_eq!(fs::read(course.join("lecture.pdf")).unwrap(), b"%PDF-a");
        assert_eq!(fs::read(course.join("lecture-2.pdf")).unwrap(), b"%PDF-b");
        // Two new files that share a name are not a clash with a source: no auto-name.
        assert_eq!(flags_of(&root, "Biology/lecture-2.pdf"), no_flags());
    }

    #[test]
    fn import_sources_unique_names_ignore_case_in_same_batch() {
        let _id = IsolatedGitIdentityGuard::with_global_email();
        let root = temp_root("import-case");
        let course = root.join("Biology");
        fs::create_dir_all(&course).unwrap();
        let a = inbox_file(&root.join("a"), "Lecture.pdf", b"%PDF-a");
        let b = inbox_file(&root.join("b"), "lecture.pdf", b"%PDF-b");

        let imported = run_import(&root, "Biology", &[&a, &b], None).unwrap();

        assert_eq!(imported, vec!["Lecture.pdf", "lecture-2.pdf"]);
        assert_eq!(fs::read(course.join("Lecture.pdf")).unwrap(), b"%PDF-a");
        assert_eq!(fs::read(course.join("lecture-2.pdf")).unwrap(), b"%PDF-b");
    }

    #[test]
    fn import_update_overwrites_the_stored_file_and_sets_no_flag() {
        let _id = IsolatedGitIdentityGuard::with_global_email();
        let root = digested_library("import-update");
        let pick = inbox_file(&root, "lecture.pdf", b"%PDF-v2");

        let imported = choose(&root, &pick, "update").unwrap();

        assert_eq!(imported, vec!["lecture.pdf"]);
        assert_eq!(fs::read(root.join("Biology/lecture.pdf")).unwrap(), b"%PDF-v2");
        assert!(!root.join("Biology/lecture-2.pdf").exists());
        assert_eq!(flags_of(&root, "Biology/lecture.pdf"), no_flags());
    }

    #[test]
    fn import_rebuild_overwrites_the_stored_file_and_sets_the_rebuild_flag() {
        let _id = IsolatedGitIdentityGuard::with_global_email();
        let root = digested_library("import-rebuild");
        let pick = inbox_file(&root, "lecture.pdf", b"%PDF-v2");

        let imported = choose(&root, &pick, "rebuild").unwrap();

        assert_eq!(imported, vec!["lecture.pdf"]);
        assert_eq!(fs::read(root.join("Biology/lecture.pdf")).unwrap(), b"%PDF-v2");
        assert_eq!(
            flags_of(&root, "Biology/lecture.pdf"),
            only(|f| f.rebuild = true)
        );
    }

    #[test]
    fn import_replace_overwrites_the_stored_file_and_sets_the_replace_pending_flag() {
        let _id = IsolatedGitIdentityGuard::with_global_email();
        let root = digested_library("import-replace");
        let pick = inbox_file(&root, "lecture.pdf", b"%PDF-v2");

        let imported = choose(&root, &pick, "replace").unwrap();

        assert_eq!(imported, vec!["lecture.pdf"]);
        assert_eq!(fs::read(root.join("Biology/lecture.pdf")).unwrap(), b"%PDF-v2");
        assert_eq!(
            flags_of(&root, "Biology/lecture.pdf"),
            only(|f| f.replace_pending = true)
        );
    }

    #[test]
    fn import_keep_both_stores_the_file_as_a_second_source_flagged_for_auto_naming() {
        let _id = IsolatedGitIdentityGuard::with_global_email();
        let root = digested_library("import-keep-both-choice");
        let pick = inbox_file(&root, "lecture.pdf", b"%PDF-v2");

        let imported = choose(&root, &pick, "keep_both").unwrap();

        assert_eq!(imported, vec!["lecture-2.pdf"]);
        assert_eq!(fs::read(root.join("Biology/lecture.pdf")).unwrap(), b"%PDF-v1");
        assert_eq!(fs::read(root.join("Biology/lecture-2.pdf")).unwrap(), b"%PDF-v2");
        assert_eq!(
            flags_of(&root, "Biology/lecture-2.pdf"),
            only(|f| f.auto_name = true)
        );
        assert_eq!(flags_of(&root, "Biology/lecture.pdf"), no_flags());
    }

    #[test]
    fn import_keep_both_clashes_with_a_source_whose_file_was_deleted() {
        let _id = IsolatedGitIdentityGuard::with_global_email();
        let root = digested_library("import-keep-both-deleted");
        fs::remove_file(root.join("Biology/lecture.pdf")).unwrap();
        let pick = inbox_file(&root, "lecture.pdf", b"%PDF-v2");

        // No choice at all: still a clash, with the old file gone from disk (D16).
        let imported = run_import(&root, "Biology", &[&pick], None).unwrap();

        assert_eq!(imported, vec!["lecture-2.pdf"]);
        assert!(!root.join("Biology/lecture.pdf").exists());
        assert_eq!(
            flags_of(&root, "Biology/lecture-2.pdf"),
            only(|f| f.auto_name = true)
        );
    }

    #[test]
    fn import_keep_both_counts_up_past_names_the_manifest_holds_and_adds_to_the_stem() {
        let _id = IsolatedGitIdentityGuard::with_global_email();
        let root = digested_library("import-keep-both-count");
        // `lecture-2.pdf` is a deleted source's path in the manifest (Q24).
        let mut manifest: serde_json::Value = serde_json::from_slice(
            &fs::read(root.join("Biology/arbor-course.json")).unwrap(),
        )
        .unwrap();
        manifest["sources"]["Biology/lecture-2.pdf"] = serde_json::json!({"source_hash": "h"});
        write_course_manifest(&root, "Biology", manifest);
        let pick = inbox_file(&root, "lecture.pdf", b"%PDF-v2");

        let imported = choose(&root, &pick, "keep_both").unwrap();
        assert_eq!(imported, vec!["lecture-3.pdf"]);

        // The suffix goes on the imported stem, so a name already ending in -2 gets another (Q93).
        let mut manifest: serde_json::Value = serde_json::from_slice(
            &fs::read(root.join("Biology/arbor-course.json")).unwrap(),
        )
        .unwrap();
        manifest["sources"]["Biology/notes-2.pdf"] = serde_json::json!({"source_hash": "h"});
        write_course_manifest(&root, "Biology", manifest);
        let notes = inbox_file(&root, "notes-2.pdf", b"%PDF-n");
        let imported = choose(&root, &notes, "keep_both").unwrap();
        assert_eq!(imported, vec!["notes-2-2.pdf"]);
    }

    #[test]
    fn import_skip_copies_nothing_and_leaves_the_file_out_of_the_result() {
        let _id = IsolatedGitIdentityGuard::with_global_email();
        let root = digested_library("import-skip");
        let pick = inbox_file(&root, "lecture.pdf", b"%PDF-v2");
        let fresh = inbox_file(&root, "fresh.pdf", b"%PDF-new");

        let imported = run_import_with(
            &root,
            "Biology",
            None,
            &[&pick, &fresh],
            &[(&pick, "skip")],
            false,
            false,
        )
        .unwrap();

        assert_eq!(imported, vec!["fresh.pdf"]);
        assert_eq!(fs::read(root.join("Biology/lecture.pdf")).unwrap(), b"%PDF-v1");
        assert!(!root.join("Biology/lecture-2.pdf").exists());
        assert_eq!(flags_of(&root, "Biology/lecture.pdf"), no_flags());
    }

    #[test]
    fn import_never_copies_a_file_with_the_stored_hash_whatever_its_choice() {
        let _id = IsolatedGitIdentityGuard::with_global_email();
        let root = digested_library("import-same-hash");
        let pick = inbox_file(&root, "lecture.pdf", b"%PDF-v1");

        for choice in [None, Some("update"), Some("rebuild"), Some("replace"), Some("keep_both"), Some("skip")] {
            let choices: Vec<(&str, &str)> = choice.map(|c| (pick.as_str(), c)).into_iter().collect();
            let imported =
                run_import_with(&root, "Biology", None, &[&pick], &choices, false, false).unwrap();
            assert!(imported.is_empty(), "{choice:?}: {imported:?}");
            assert!(!root.join("Biology/lecture-2.pdf").exists(), "{choice:?}");
            assert_eq!(flags_of(&root, "Biology/lecture.pdf"), no_flags(), "{choice:?}");
        }
        // A job running doesn't refuse a file that would not be copied.
        let imported = run_import_with(
            &root,
            "Biology",
            None,
            &[&pick],
            &[(&pick, "replace")],
            true,
            false,
        )
        .unwrap();
        assert!(imported.is_empty());
    }

    #[test]
    fn import_compares_the_source_s_latest_hash_not_an_older_records() {
        let _id = IsolatedGitIdentityGuard::with_global_email();
        let root = digested_library("import-latest-hash");
        // An old record carries the hash of an earlier version; `sources` has the latest.
        let mut manifest: serde_json::Value = serde_json::from_slice(
            &fs::read(root.join("Biology/arbor-course.json")).unwrap(),
        )
        .unwrap();
        manifest["records"].as_array_mut().unwrap().insert(
            0,
            serde_json::json!({
                "source_path": "Biology/lecture.pdf",
                "source_hash": HASH_OLD,
                "digest_file": "digests/d.md",
            }),
        );
        write_course_manifest(&root, "Biology", manifest);
        let old_version = inbox_file(&root, "lecture.pdf", b"%PDF-old");

        let imported = choose(&root, &old_version, "keep_both").unwrap();

        assert_eq!(imported, vec!["lecture-2.pdf"]);
    }

    #[test]
    fn import_falls_back_to_the_latest_record_hash_when_the_source_has_no_entry() {
        let _id = IsolatedGitIdentityGuard::with_global_email();
        let root = digested_library("import-record-hash");
        write_course_manifest(
            &root,
            "Biology",
            serde_json::json!({
                "version": 1,
                "records": [
                    {"source_path": "Biology/lecture.pdf", "source_hash": HASH_OLD, "digest_file": "digests/d.md"},
                    {"source_path": "Biology/lecture.pdf", "source_hash": HASH_V1, "digest_file": "digests/d.md"},
                ],
            }),
        );
        let same = inbox_file(&root, "lecture.pdf", b"%PDF-v1");

        let imported = choose(&root, &same, "update").unwrap();

        assert!(imported.is_empty());
    }

    #[test]
    fn import_refuses_update_rebuild_and_replace_while_a_job_runs_in_the_class() {
        let _id = IsolatedGitIdentityGuard::with_global_email();
        let root = digested_library("import-busy");
        let pick = inbox_file(&root, "lecture.pdf", b"%PDF-v2");
        let fresh = inbox_file(&root, "fresh.pdf", b"%PDF-new");

        for choice in ["update", "rebuild", "replace"] {
            let err = run_import_with(
                &root,
                "Biology",
                None,
                &[&fresh, &pick],
                &[(&pick, choice)],
                true,
                false,
            )
            .unwrap_err();
            assert_eq!(err, JOB_RUNNING, "{choice}");
            // Refused before anything is copied: not even the other file.
            assert_eq!(fs::read(root.join("Biology/lecture.pdf")).unwrap(), b"%PDF-v1");
            assert!(!root.join("Biology/fresh.pdf").exists(), "{choice}");
            assert_eq!(flags_of(&root, "Biology/lecture.pdf"), no_flags(), "{choice}");
        }

        // Keep both and skip stay available (D3).
        let kept =
            run_import_with(&root, "Biology", None, &[&pick], &[(&pick, "keep_both")], true, false)
                .unwrap();
        assert_eq!(kept, vec!["lecture-2.pdf"]);
        let skipped =
            run_import_with(&root, "Biology", None, &[&pick], &[(&pick, "skip")], true, false)
                .unwrap();
        assert!(skipped.is_empty());
    }

    #[test]
    fn import_rebuild_and_replace_act_as_update_for_a_file_with_no_lecture() {
        let _id = IsolatedGitIdentityGuard::with_global_email();
        // On disk, never digested: no manifest at all.
        let root = temp_root("import-not-digested");
        let course = root.join("Biology");
        fs::create_dir_all(&course).unwrap();
        fs::write(course.join("lecture.pdf"), b"%PDF-v1").unwrap();
        for choice in ["rebuild", "replace", "update"] {
            let pick = inbox_file(&root, "lecture.pdf", format!("%PDF-{choice}").as_bytes());
            let imported = choose(&root, &pick, choice).unwrap();
            assert_eq!(imported, vec!["lecture.pdf"], "{choice}");
            assert_eq!(
                fs::read(course.join("lecture.pdf")).unwrap(),
                format!("%PDF-{choice}").into_bytes()
            );
            assert_eq!(flags_of(&root, "Biology/lecture.pdf"), no_flags(), "{choice}");
        }
        assert!(!course.join("lecture-2.pdf").exists());

        // In the manifest, but its digest file is gone: no lecture left to rebuild or replace.
        let root = digested_library("import-lecture-gone");
        fs::remove_file(root.join("Biology/digests/d.md")).unwrap();
        for choice in ["rebuild", "replace"] {
            let pick = inbox_file(&root, "lecture.pdf", format!("%PDF-{choice}").as_bytes());
            choose(&root, &pick, choice).unwrap();
            assert_eq!(flags_of(&root, "Biology/lecture.pdf"), no_flags(), "{choice}");
        }
    }

    #[test]
    fn import_rejects_an_unknown_choice_before_copying_anything() {
        let _id = IsolatedGitIdentityGuard::with_global_email();
        let root = digested_library("import-bad-choice");
        let pick = inbox_file(&root, "lecture.pdf", b"%PDF-v2");
        let fresh = inbox_file(&root, "fresh.pdf", b"%PDF-new");

        let err = run_import_with(
            &root,
            "Biology",
            None,
            &[&fresh, &pick],
            &[(&pick, "overwrite")],
            false,
            false,
        )
        .unwrap_err();

        assert!(err.contains("Invalid choice"), "{err}");
        assert!(err.contains("overwrite"), "{err}");
        assert!(!root.join("Biology/fresh.pdf").exists());
        assert_eq!(fs::read(root.join("Biology/lecture.pdf")).unwrap(), b"%PDF-v1");

        // A key that is not among the picked paths is ignored, whatever its value (Q34).
        let imported = run_import_with(
            &root,
            "Biology",
            None,
            &[&fresh],
            &[("/not/a/picked/path.pdf", "overwrite")],
            false,
            false,
        )
        .unwrap();
        assert_eq!(imported, vec!["fresh.pdf"]);
    }

    #[test]
    fn import_ignores_a_choice_for_a_file_that_does_not_clash() {
        let _id = IsolatedGitIdentityGuard::with_global_email();
        let root = digested_library("import-choice-no-clash");
        for choice in ["replace", "rebuild", "update", "keep_both"] {
            let fresh = inbox_file(&root, &format!("fresh-{choice}.pdf"), b"%PDF-new");
            let imported = choose(&root, &fresh, choice).unwrap();
            assert_eq!(imported, vec![format!("fresh-{choice}.pdf")]);
            assert_eq!(
                flags_of(&root, &format!("Biology/fresh-{choice}.pdf")),
                no_flags(),
                "{choice}"
            );
        }
        let skipped = inbox_file(&root, "skipped.pdf", b"%PDF-new");
        // `skip` is a choice about a clash too: nothing to skip when nothing clashes.
        assert_eq!(choose(&root, &skipped, "skip").unwrap(), vec!["skipped.pdf"]);
    }

    #[test]
    fn import_clash_is_per_folder_and_names_are_compared_lowercased() {
        let _id = IsolatedGitIdentityGuard::with_global_email();
        let root = digested_library("import-folders");
        // The manifest holds `Biology/lecture.pdf`; a file named LECTURE.PDF clashes (D16).
        let upper = inbox_file(&root, "LECTURE.PDF", b"%PDF-v2");
        assert_eq!(
            run_import(&root, "Biology", &[&upper], None).unwrap(),
            vec!["LECTURE-2.PDF"]
        );
        // The same name in a folder the manifest has no such source in is no clash.
        let plain = inbox_file(&root, "lecture.pdf", b"%PDF-v2");
        assert_eq!(
            run_import(&root, "Biology", &[&plain], Some("Unit 2")).unwrap(),
            vec!["lecture.pdf"]
        );
        assert_eq!(flags_of(&root, "Biology/Unit 2/lecture.pdf"), no_flags());
        // A source in a subfolder clashes only with an import into that subfolder.
        let mut manifest: serde_json::Value = serde_json::from_slice(
            &fs::read(root.join("Biology/arbor-course.json")).unwrap(),
        )
        .unwrap();
        manifest["sources"]["Biology/Unit 3/slides.pdf"] = serde_json::json!({"source_hash": "h"});
        write_course_manifest(&root, "Biology", manifest);
        let slides = inbox_file(&root, "slides.pdf", b"%PDF-s");
        assert_eq!(
            run_import(&root, "Biology", &[&slides], None).unwrap(),
            vec!["slides.pdf"]
        );
        assert_eq!(
            run_import(&root, "Biology", &[&slides], Some("Unit 3")).unwrap(),
            vec!["slides-2.pdf"]
        );
        assert_eq!(
            flags_of(&root, "Biology/Unit 3/slides-2.pdf"),
            only(|f| f.auto_name = true)
        );
    }

    #[test]
    fn import_a_picked_file_already_inside_the_import_folder_is_never_a_clash() {
        let _id = IsolatedGitIdentityGuard::with_global_email();
        let root = digested_library("import-inside-clash");
        let inside = root.join("Biology/lecture.pdf").to_string_lossy().into_owned();

        for choice in ["replace", "rebuild", "update", "keep_both"] {
            let imported = choose(&root, &inside, choice).unwrap();
            assert_eq!(imported, vec!["lecture.pdf"], "{choice}");
        }

        assert_eq!(fs::read(root.join("Biology/lecture.pdf")).unwrap(), b"%PDF-v1");
        assert!(!root.join("Biology/lecture-2.pdf").exists());
        assert_eq!(flags_of(&root, "Biology/lecture.pdf"), no_flags());
        // Even while a job runs: nothing is written.
        let busy = run_import_with(&root, "Biology", None, &[&inside], &[(&inside, "replace")], true, false)
            .unwrap();
        assert_eq!(busy, vec!["lecture.pdf"]);
    }

    #[test]
    fn import_update_writes_to_the_stored_path_keeping_its_spelling() {
        let _id = IsolatedGitIdentityGuard::with_global_email();
        let root = temp_root("import-spelling");
        let course = root.join("Biology");
        fs::create_dir_all(&course).unwrap();
        fs::write(course.join("Lecture Notes.pdf"), b"%PDF-v1").unwrap();
        write_course_manifest(
            &root,
            "Biology",
            serde_json::json!({
                "version": 2,
                "records": [],
                "sources": {"Biology/Lecture Notes.pdf": {"source_hash": HASH_V1}},
            }),
        );
        let pick = inbox_file(&root, "lecture notes.pdf", b"%PDF-v2");

        let imported = choose(&root, &pick, "update").unwrap();

        assert_eq!(imported, vec!["Lecture Notes.pdf"]);
        assert_eq!(fs::read(course.join("Lecture Notes.pdf")).unwrap(), b"%PDF-v2");
        assert!(!course.join("lecture notes.pdf").exists());
    }

    #[test]
    fn import_update_writes_the_file_back_when_the_source_was_deleted_after_its_digest() {
        let _id = IsolatedGitIdentityGuard::with_global_email();
        let root = digested_library("import-recreate");
        fs::remove_file(root.join("Biology/lecture.pdf")).unwrap();
        let pick = inbox_file(&root, "lecture.pdf", b"%PDF-v2");

        let imported = choose(&root, &pick, "rebuild").unwrap();

        assert_eq!(imported, vec!["lecture.pdf"]);
        assert_eq!(fs::read(root.join("Biology/lecture.pdf")).unwrap(), b"%PDF-v2");
        assert_eq!(
            flags_of(&root, "Biology/lecture.pdf"),
            only(|f| f.rebuild = true)
        );
    }

    #[test]
    fn import_with_an_ssh_worker_ignores_choices_and_copies_as_today() {
        let _id = IsolatedGitIdentityGuard::with_global_email();
        let root = digested_library("import-ssh");
        let pick = inbox_file(&root, "lecture.pdf", b"%PDF-v2");
        let same = inbox_file(&root.join("again"), "lecture.pdf", b"%PDF-v1");

        // Today's import: the same name replaces the file, whatever the choice, and a busy
        // class, an unknown choice and a stored hash make no difference.
        for choice in ["keep_both", "skip", "bogus"] {
            let imported = run_import_with(
                &root,
                "Biology",
                None,
                &[&pick],
                &[(&pick, choice)],
                true,
                true,
            )
            .unwrap();
            assert_eq!(imported, vec!["lecture.pdf"], "{choice}");
            assert_eq!(fs::read(root.join("Biology/lecture.pdf")).unwrap(), b"%PDF-v2");
        }
        let imported = run_import_with(&root, "Biology", None, &[&same], &[], false, true).unwrap();
        assert_eq!(imported, vec!["lecture.pdf"]);
        assert_eq!(fs::read(root.join("Biology/lecture.pdf")).unwrap(), b"%PDF-v1");
        assert!(!root.join("Biology/lecture-2.pdf").exists());
        // No flags were written: there is no flags file at all.
        assert!(!source_flags::flags_path(root.to_str().unwrap()).unwrap().exists());
        // Same-named files in one batch still get -2, as before.
        let a = inbox_file(&root.join("a"), "new.pdf", b"%PDF-a");
        let b = inbox_file(&root.join("b"), "new.pdf", b"%PDF-b");
        assert_eq!(
            run_import_with(&root, "Biology", None, &[&a, &b], &[], false, true).unwrap(),
            vec!["new.pdf", "new-2.pdf"]
        );
    }

    #[test]
    fn a_manifest_with_the_lectures_map_loads() {
        let _id = IsolatedGitIdentityGuard::with_global_email();
        let root = digested_library("import-lectures-map");
        let course = root.join("Biology");

        // The reader `list_digests` uses: it ignores the added map.
        let manifest = load_arbor_course_manifest(&course).expect("loads");
        assert_eq!(
            record_for_digest(&manifest, "digests/d.md").and_then(|r| r.source_path.as_deref()),
            Some("Biology/lecture.pdf")
        );
        let listed =
            block_on_cmd(list_digests(root.to_string_lossy().into_owned(), "Biology".into()))
                .unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].source_path.as_deref(), Some("Biology/lecture.pdf"));

        // And the import reads its sources from it.
        let pick = inbox_file(&root, "lecture.pdf", b"%PDF-v2");
        assert_eq!(choose(&root, &pick, "update").unwrap(), vec!["lecture.pdf"]);
    }

    #[test]
    fn import_takes_the_repo_lock_for_the_flag_write_and_the_copy() {
        let _id = IsolatedGitIdentityGuard::with_global_email();
        let root = digested_library("import-repo-lock");
        fs::create_dir_all(root.join(".git")).unwrap();
        let lock_path = jobs::repo_lock_path(&root).unwrap();
        fs::create_dir_all(lock_path.parent().unwrap()).unwrap();
        let held = fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)
            .unwrap();
        held.lock().unwrap();
        let pick = inbox_file(&root, "lecture.pdf", b"%PDF-v2");

        let worker_root = root.clone();
        let worker_pick = pick.clone();
        let import = std::thread::spawn(move || {
            let is_busy = || false;
            let env = ImportEnv {
                remote: false,
                class_busy: &is_busy,
                repo_lock_timeout: Duration::from_secs(10),
                flags_lock_timeout: Duration::from_secs(1),
            };
            let choices = HashMap::from([(worker_pick.clone(), "replace".to_string())]);
            import_sources_in(
                worker_root.to_str().unwrap(),
                "Biology",
                vec![worker_pick],
                None,
                &choices,
                &env,
            )
        });

        std::thread::sleep(Duration::from_millis(400));
        assert!(!import.is_finished(), "the import went ahead while the lock was held");
        assert_eq!(fs::read(root.join("Biology/lecture.pdf")).unwrap(), b"%PDF-v1");
        assert_eq!(flags_of(&root, "Biology/lecture.pdf"), no_flags());

        drop(held);
        let imported = import.join().unwrap().unwrap();
        assert_eq!(imported, vec!["lecture.pdf"]);
        assert_eq!(fs::read(root.join("Biology/lecture.pdf")).unwrap(), b"%PDF-v2");
        assert_eq!(
            flags_of(&root, "Biology/lecture.pdf"),
            only(|f| f.replace_pending = true)
        );
    }

    #[test]
    fn import_gives_up_and_changes_nothing_when_the_repo_lock_stays_held() {
        let _id = IsolatedGitIdentityGuard::with_global_email();
        let root = digested_library("import-repo-lock-timeout");
        fs::create_dir_all(root.join(".git")).unwrap();
        let lock_path = jobs::repo_lock_path(&root).unwrap();
        fs::create_dir_all(lock_path.parent().unwrap()).unwrap();
        let held = fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)
            .unwrap();
        held.lock().unwrap();
        let pick = inbox_file(&root, "lecture.pdf", b"%PDF-v2");
        let is_busy = || false;
        let env = ImportEnv {
            remote: false,
            class_busy: &is_busy,
            repo_lock_timeout: Duration::from_millis(250),
            flags_lock_timeout: Duration::from_secs(1),
        };
        let choices = HashMap::from([(pick.clone(), "replace".to_string())]);

        let err = import_sources_in(root.to_str().unwrap(), "Biology", vec![pick], None, &choices, &env)
            .unwrap_err();

        assert!(err.contains("library is busy"), "{err}");
        assert_eq!(fs::read(root.join("Biology/lecture.pdf")).unwrap(), b"%PDF-v1");
        assert_eq!(flags_of(&root, "Biology/lecture.pdf"), no_flags());
    }

    #[test]
    fn import_changes_nothing_when_the_flags_lock_stays_held() {
        let _id = IsolatedGitIdentityGuard::with_global_email();
        let root = digested_library("import-flags-lock");
        let flags_dir = source_flags::flags_path(root.to_str().unwrap())
            .unwrap()
            .parent()
            .unwrap()
            .to_path_buf();
        fs::create_dir_all(&flags_dir).unwrap();
        let held = fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(flags_dir.join("source-flags.lock"))
            .unwrap();
        held.lock().unwrap();
        let pick = inbox_file(&root, "lecture.pdf", b"%PDF-v2");

        let err = choose(&root, &pick, "replace").unwrap_err();

        assert_eq!(err, FLAGS_FAILED);
        assert_eq!(fs::read(root.join("Biology/lecture.pdf")).unwrap(), b"%PDF-v1");
        drop(held);
        assert_eq!(flags_of(&root, "Biology/lecture.pdf"), no_flags());
        let kept = choose(&root, &pick, "keep_both");
        assert_eq!(kept.unwrap(), vec!["lecture-2.pdf"]);
    }

    #[test]
    fn import_names_the_file_a_copy_failed_on_and_takes_its_flag_back() {
        let _id = IsolatedGitIdentityGuard::with_global_email();
        let root = digested_library("import-copy-fails");
        // The stored path is now a directory, so writing the file there fails.
        fs::remove_file(root.join("Biology/lecture.pdf")).unwrap();
        fs::create_dir(root.join("Biology/lecture.pdf")).unwrap();
        let fresh = inbox_file(&root, "fresh.pdf", b"%PDF-new");
        let pick = inbox_file(&root, "lecture.pdf", b"%PDF-v2");

        let err = run_import_with(
            &root,
            "Biology",
            None,
            &[&fresh, &pick],
            &[(&pick, "replace")],
            false,
            false,
        )
        .unwrap_err();

        assert!(err.contains("lecture.pdf"), "{err}");
        // The failed file's flag is undone and its temp file is gone, and the file copied
        // before the failure is taken back (C75): a retry must not find it as a clash.
        assert!(!root.join("Biology/fresh.pdf").exists());
        assert_eq!(flags_of(&root, "Biology/lecture.pdf"), no_flags());
        assert_eq!(temp_leftovers(&root.join("Biology")), Vec::<String>::new());
    }

    /// The names in `dir`, sorted: what a failed import must leave as it found it.
    fn names_in(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn import_with_a_damaged_flags_file_copies_nothing_and_a_retry_adds_no_second_copy() {
        let _id = IsolatedGitIdentityGuard::with_global_email();
        let root = digested_library("import-damaged-flags");
        let course = root.join("Biology");
        let fresh = inbox_file(&root, "new.pdf", b"%PDF-new");
        let clash = inbox_file(&root, "lecture.pdf", b"%PDF-v2");
        let flags = source_flags::flags_path(root.to_str().unwrap()).unwrap();
        fs::create_dir_all(flags.parent().unwrap()).unwrap();
        fs::write(&flags, b"not json").unwrap();
        let before = names_in(&course);

        let err = run_import(&root, "Biology", &[&fresh, &clash], None).unwrap_err();

        assert!(err.contains("damaged"), "{err}");
        assert_eq!(names_in(&course), before);
        // The flags file is fixed and the same two files are picked again: each is stored once.
        fs::remove_file(&flags).unwrap();
        let imported = run_import(&root, "Biology", &[&fresh, &clash], None).unwrap();
        assert_eq!(imported, vec!["new.pdf", "lecture-2.pdf"]);
        let mut expected = before;
        expected.extend(["lecture-2.pdf".to_string(), "new.pdf".to_string()]);
        expected.sort();
        assert_eq!(names_in(&course), expected);
    }

    #[test]
    fn import_takes_back_the_copies_it_made_when_a_later_flag_write_times_out() {
        let _id = IsolatedGitIdentityGuard::with_global_email();
        let root = digested_library("import-flags-lock-batch");
        let course = root.join("Biology");
        let flags_dir = source_flags::flags_path(root.to_str().unwrap())
            .unwrap()
            .parent()
            .unwrap()
            .to_path_buf();
        fs::create_dir_all(&flags_dir).unwrap();
        let held = fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(flags_dir.join("source-flags.lock"))
            .unwrap();
        held.lock().unwrap();
        let fresh = inbox_file(&root, "new.pdf", b"%PDF-new");
        let clash = inbox_file(&root, "lecture.pdf", b"%PDF-v2");
        let before = names_in(&course);

        // `new.pdf` is copied first; the flag of `lecture-2.pdf` then can't be written.
        let err = run_import(&root, "Biology", &[&fresh, &clash], None).unwrap_err();

        assert_eq!(err, FLAGS_FAILED);
        assert_eq!(names_in(&course), before);
        drop(held);
        let imported = run_import(&root, "Biology", &[&fresh, &clash], None).unwrap();
        assert_eq!(imported, vec!["new.pdf", "lecture-2.pdf"]);
    }

    #[test]
    fn import_takes_back_a_kept_copy_and_its_flag_when_a_later_file_fails() {
        let _id = IsolatedGitIdentityGuard::with_global_email();
        let root = digested_library("import-batch-takes-back");
        let course = root.join("Biology");
        // `notes.pdf` is on disk with no manifest entry: a pick of that name is kept beside it.
        fs::write(course.join("notes.pdf"), b"%PDF-notes").unwrap();
        // The stored path of `lecture.pdf` is a directory, so writing the file there fails.
        fs::remove_file(course.join("lecture.pdf")).unwrap();
        fs::create_dir(course.join("lecture.pdf")).unwrap();
        let notes = inbox_file(&root, "notes.pdf", b"%PDF-new-notes");
        let fresh = inbox_file(&root, "fresh.pdf", b"%PDF-fresh");
        let pick = inbox_file(&root, "lecture.pdf", b"%PDF-v2");
        let before = names_in(&course);

        let err = run_import_with(
            &root,
            "Biology",
            None,
            &[&notes, &fresh, &pick],
            &[(&pick, "replace")],
            false,
            false,
        )
        .unwrap_err();

        assert!(err.contains("lecture.pdf"), "{err}");
        assert_eq!(names_in(&course), before);
        assert_eq!(flags_of(&root, "Biology/notes-2.pdf"), no_flags());
        assert_eq!(flags_of(&root, "Biology/lecture.pdf"), no_flags());
    }

    #[test]
    fn import_takes_back_only_its_own_copy_when_a_file_took_the_planned_name_meanwhile() {
        let _id = IsolatedGitIdentityGuard::with_global_email();
        let root = digested_library("import-batch-not-ours");
        let course = root.join("Biology");
        fs::remove_file(course.join("lecture.pdf")).unwrap();
        fs::create_dir(course.join("lecture.pdf")).unwrap();
        let fresh = inbox_file(&root, "fresh.pdf", b"%PDF-picked");
        let pick = inbox_file(&root, "lecture.pdf", b"%PDF-v2");
        let theirs = course.join("fresh.pdf");

        // A sync pulls `fresh.pdf` after the plan: the picked file lands as `fresh-2.pdf`, and
        // the failing update after it takes that copy back, and only that one.
        let err = run_import_racing(&root, &[&fresh, &pick], &[(&pick, "update")], || {
            fs::write(&theirs, b"%PDF-theirs").unwrap()
        })
        .unwrap_err();

        assert!(err.contains("lecture.pdf"), "{err}");
        assert_eq!(fs::read(&theirs).unwrap(), b"%PDF-theirs");
        assert!(!course.join("fresh-2.pdf").exists());
        assert_eq!(flags_of(&root, "Biology/fresh-2.pdf"), no_flags());
    }

    #[test]
    fn import_of_a_new_file_clears_the_flags_a_deleted_kept_copy_left_at_its_name() {
        let _id = IsolatedGitIdentityGuard::with_global_email();
        let root = digested_library("import-clears-leftover-flags");
        let course = root.join("Biology");
        let pick = inbox_file(&root, "lecture.pdf", b"%PDF-v2");
        // Kept beside the stored file as lecture-2.pdf, flagged auto_name.
        assert_eq!(
            run_import(&root, "Biology", &[&pick], None).unwrap(),
            vec!["lecture-2.pdf"]
        );
        // The user deletes that copy before it is digested or renamed, then imports a file of
        // their own that happens to have that name: it clashes with nothing, so it keeps it.
        fs::remove_file(course.join("lecture-2.pdf")).unwrap();
        let mine = inbox_file(&root.join("other"), "lecture-2.pdf", b"%PDF-mine");

        assert_eq!(
            run_import(&root, "Biology", &[&mine], None).unwrap(),
            vec!["lecture-2.pdf"]
        );
        assert_eq!(flags_of(&root, "Biology/lecture-2.pdf"), no_flags());
    }

    #[test]
    fn import_of_a_new_file_replaces_leftover_rebuild_and_replace_flags_at_its_name() {
        let _id = IsolatedGitIdentityGuard::with_global_email();
        let root = digested_library("import-clears-leftover-rebuild");
        let rooted = root.to_str().unwrap();
        // Flags a take-back couldn't remove, or a stored file deleted by hand, left behind.
        source_flags::update_flags_within(
            rooted,
            "Biology/notes.pdf",
            |f| {
                f.auto_name = true;
                f.rebuild = true;
                f.replace_pending = true;
            },
            Duration::from_secs(1),
        )
        .unwrap();
        let notes = inbox_file(&root, "notes.pdf", b"%PDF-notes");

        assert_eq!(
            run_import(&root, "Biology", &[&notes], None).unwrap(),
            vec!["notes.pdf"]
        );
        assert_eq!(flags_of(&root, "Biology/notes.pdf"), no_flags());
    }

    #[test]
    fn import_of_a_new_file_with_a_damaged_flags_file_still_imports_and_leaves_it_alone() {
        let _id = IsolatedGitIdentityGuard::with_global_email();
        let root = digested_library("import-new-file-damaged-flags");
        let path = source_flags::flags_path(root.to_str().unwrap()).unwrap();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, b"not json").unwrap();
        let fresh = inbox_file(&root, "fresh.pdf", b"%PDF-fresh");

        assert_eq!(
            run_import(&root, "Biology", &[&fresh], None).unwrap(),
            vec!["fresh.pdf"]
        );
        assert_eq!(fs::read(&path).unwrap(), b"not json");
    }

    #[test]
    fn import_gives_each_clashing_file_of_one_batch_its_own_name() {
        let _id = IsolatedGitIdentityGuard::with_global_email();
        let root = digested_library("import-batch-clash");
        let a = inbox_file(&root.join("a"), "lecture.pdf", b"%PDF-a");
        let b = inbox_file(&root.join("b"), "lecture.pdf", b"%PDF-b");

        let imported = run_import(&root, "Biology", &[&a, &b], None).unwrap();

        assert_eq!(imported, vec!["lecture-2.pdf", "lecture-3.pdf"]);
        assert_eq!(
            flags_of(&root, "Biology/lecture-3.pdf"),
            only(|f| f.auto_name = true)
        );
    }

    #[test]
    fn import_never_writes_two_picked_files_onto_one_stored_file() {
        let _id = IsolatedGitIdentityGuard::with_global_email();
        let root = digested_library("import-batch-update");
        let a = inbox_file(&root.join("a"), "lecture.pdf", b"%PDF-a");
        let b = inbox_file(&root.join("b"), "lecture.pdf", b"%PDF-b");

        let imported = run_import_with(
            &root,
            "Biology",
            None,
            &[&a, &b],
            &[(&a, "update"), (&b, "update")],
            false,
            false,
        )
        .unwrap();

        // The first updates the stored file; the second would overwrite it, so it is kept.
        assert_eq!(imported, vec!["lecture.pdf", "lecture-2.pdf"]);
        assert_eq!(fs::read(root.join("Biology/lecture.pdf")).unwrap(), b"%PDF-a");
        assert_eq!(fs::read(root.join("Biology/lecture-2.pdf")).unwrap(), b"%PDF-b");
    }

    /// Import with `race` run once, after the plan and under the repo lock, before the first
    /// copy. It stands in for a writer whose file lands in the class between the scan and the
    /// copy: a sync pull, a cloud client, or a filesystem that folds one name onto another. The
    /// hook rides on `class_busy`, which `import_sources_in` asks only when a pick overwrites a
    /// stored file, so a racing test picks one file with `update`.
    fn run_import_racing(
        root: &Path,
        picks: &[&str],
        choices: &[(&str, &str)],
        race: impl Fn(),
    ) -> Result<Vec<String>, String> {
        let hook = || {
            race();
            false
        };
        let env = ImportEnv {
            remote: false,
            class_busy: &hook,
            repo_lock_timeout: Duration::from_secs(2),
            flags_lock_timeout: Duration::from_millis(200),
        };
        let choices = choices
            .iter()
            .map(|(path, choice)| (path.to_string(), choice.to_string()))
            .collect();
        import_sources_in(
            root.to_str().unwrap(),
            "Biology",
            picks.iter().map(|p| p.to_string()).collect(),
            None,
            &choices,
            &env,
        )
    }

    /// Names in `dir` that look like this import's temp files.
    fn temp_leftovers(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name.contains("arbor-tmp"))
            .collect();
        names.sort();
        names
    }

    #[test]
    fn import_never_overwrites_a_file_that_appears_between_the_scan_and_the_copy() {
        let _id = IsolatedGitIdentityGuard::with_global_email();
        let root = digested_library("import-race-new-file");
        let course = root.join("Biology");
        let update = inbox_file(&root, "lecture.pdf", b"%PDF-v2");
        let fresh = inbox_file(&root, "fresh.pdf", b"%PDF-picked");
        let theirs = course.join("fresh.pdf");

        let imported = run_import_racing(&root, &[&update, &fresh], &[(&update, "update")], || {
            fs::write(&theirs, b"%PDF-theirs").unwrap()
        })
        .unwrap();

        // The other writer's bytes survive, and the picked file lands under the next free name,
        // flagged like any file kept beside another.
        assert_eq!(imported, vec!["lecture.pdf", "fresh-2.pdf"]);
        assert_eq!(fs::read(&theirs).unwrap(), b"%PDF-theirs");
        assert_eq!(fs::read(course.join("fresh-2.pdf")).unwrap(), b"%PDF-picked");
        assert_eq!(flags_of(&root, "Biology/fresh-2.pdf"), only(|f| f.auto_name = true));
        assert_eq!(flags_of(&root, "Biology/fresh.pdf"), no_flags());
    }

    #[test]
    fn import_keeps_both_under_the_next_name_when_the_planned_name_is_taken_by_copy_time() {
        let _id = IsolatedGitIdentityGuard::with_global_email();
        let root = digested_library("import-race-keep-both");
        let course = root.join("Biology");
        fs::write(course.join("notes.pdf"), b"%PDF-old-notes").unwrap();
        let dup = inbox_file(&root, "lecture.pdf", b"%PDF-v2"); // clashes: kept as lecture-2.pdf
        let notes = inbox_file(&root, "notes.pdf", b"%PDF-new-notes");
        let theirs = course.join("lecture-2.pdf");

        let imported = run_import_racing(&root, &[&dup, &notes], &[(&notes, "update")], || {
            fs::write(&theirs, b"%PDF-theirs").unwrap()
        })
        .unwrap();

        assert_eq!(imported, vec!["lecture-3.pdf", "notes.pdf"]);
        assert_eq!(fs::read(&theirs).unwrap(), b"%PDF-theirs");
        assert_eq!(fs::read(course.join("lecture-3.pdf")).unwrap(), b"%PDF-v2");
        assert_eq!(flags_of(&root, "Biology/lecture-3.pdf"), only(|f| f.auto_name = true));
        assert_eq!(flags_of(&root, "Biology/lecture-2.pdf"), no_flags());
        assert_eq!(fs::read(course.join("notes.pdf")).unwrap(), b"%PDF-new-notes");
    }

    #[test]
    fn import_never_overwrites_a_name_the_filesystem_folds_onto_an_existing_file() {
        // On macOS a name in NFC and the same name in NFD are one directory entry, so the scan
        // (which compares lowercased names, with no Unicode normalisation: D16, Q49) sees `Cafe\u{301}.pdf`
        // and a picked `Caf\u{e9}.pdf` as different names, and the copy lands on the file that is
        // there. ext4 keeps the two apart, so the fold is simulated: once the plan is made,
        // the NFC name is made a second name for the NFD file, as such a filesystem does.
        let _id = IsolatedGitIdentityGuard::with_global_email();
        let root = digested_library("import-fold");
        let course = root.join("Biology");
        let nfd = course.join("Cafe\u{301}.pdf");
        let nfc = course.join("Caf\u{e9}.pdf");
        fs::write(&nfd, b"%PDF-already-here").unwrap();
        let update = inbox_file(&root, "lecture.pdf", b"%PDF-v2");
        let cafe = inbox_file(&root, "Caf\u{e9}.pdf", b"%PDF-picked-cafe");

        let imported = run_import_racing(&root, &[&update, &cafe], &[(&update, "update")], || {
            fs::hard_link(&nfd, &nfc).unwrap()
        })
        .unwrap();

        assert_eq!(imported, vec!["lecture.pdf", "Caf\u{e9}-2.pdf"]);
        assert_eq!(fs::read(&nfd).unwrap(), b"%PDF-already-here");
        assert_eq!(fs::read(&nfc).unwrap(), b"%PDF-already-here");
        assert_eq!(fs::read(course.join("Caf\u{e9}-2.pdf")).unwrap(), b"%PDF-picked-cafe");
    }

    #[test]
    fn import_counts_only_supported_regular_files_as_clashes_like_the_worker() {
        // The worker's `classify-import` on this very library says: `notes.PDF` clashes (a
        // source whose file is gone), `sub.pdf` doesn't (another folder's), `DISK.pdf` clashes
        // (a file on disk with no manifest entry, case apart), `folder.pdf` doesn't (a
        // directory has the name), `readme.pdf` doesn't, `disk.pdf` picked from inside the
        // class doesn't. The import has to agree, or the dialog and the import differ.
        let _id = IsolatedGitIdentityGuard::with_global_email();
        let root = temp_root("import-parity");
        let course = root.join("Biology");
        fs::create_dir_all(course.join("digests")).unwrap();
        fs::create_dir_all(course.join("Unit 2")).unwrap();
        fs::create_dir_all(course.join("folder.pdf")).unwrap();
        fs::write(course.join("digests/d.md"), "# Notes\n").unwrap();
        fs::write(course.join("disk.pdf"), b"%PDF-disk").unwrap();
        fs::write(course.join("Unit 2/sub.pdf"), b"%PDF-sub").unwrap();
        fs::write(course.join("readme.txt"), b"x").unwrap();
        let source = |hash: &str| {
            serde_json::json!({
                "source_hash": hash, "page_count": 1, "fingerprint_kind": "pdf_image",
                "page_fingerprints": ["fp"], "updated_at": "2026-01-01T00:00:00Z",
            })
        };
        write_course_manifest(
            &root,
            "Biology",
            serde_json::json!({
                "version": 2,
                "records": [
                    {"source_path": "Biology/Notes.pdf", "source_hash": "h1", "digest_file": "digests/d.md", "start_page": 1, "end_page": 1, "page_count": 1},
                    {"source_path": "Biology/Unit 2/sub.pdf", "source_hash": "h2", "digest_file": "digests/e.md", "start_page": 1, "end_page": 1, "page_count": 1},
                ],
                "sources": {"Biology/Notes.pdf": source("h1"), "Biology/Unit 2/sub.pdf": source("h2")},
            }),
        );
        let picks = [
            inbox_file(&root, "notes.PDF", b"%PDF-n"),
            inbox_file(&root, "sub.pdf", b"%PDF-s"),
            inbox_file(&root, "DISK.pdf", b"%PDF-d"),
            inbox_file(&root, "folder.pdf", b"%PDF-f"),
            inbox_file(&root, "readme.pdf", b"%PDF-r"),
            course.join("disk.pdf").to_string_lossy().into_owned(),
        ];
        let picks: Vec<&str> = picks.iter().map(String::as_str).collect();

        let imported = run_import(&root, "Biology", &picks, None).unwrap();

        // A name a directory has can't be written, so that file gets `-2` too, but it isn't a
        // clash: no flag, which is what the clash rows (and `auto_name`) are for.
        assert_eq!(
            imported,
            vec!["notes-2.PDF", "sub.pdf", "DISK-2.pdf", "folder-2.pdf", "readme.pdf", "disk.pdf"]
        );
        let flagged = |name: &str| flags_of(&root, &format!("Biology/{name}"));
        assert_eq!(flagged("notes-2.PDF"), only(|f| f.auto_name = true));
        assert_eq!(flagged("DISK-2.pdf"), only(|f| f.auto_name = true));
        for name in ["sub.pdf", "folder-2.pdf", "readme.pdf"] {
            assert_eq!(flagged(name), no_flags(), "{name}");
        }
        assert!(course.join("folder.pdf").is_dir());
    }

    #[cfg(unix)]
    #[test]
    fn import_follows_a_symlink_to_decide_whether_a_name_on_disk_is_a_file() {
        // The worker's `_on_disk` asks `is_file()`, which follows links: a link to a file is a
        // source, a link to a folder (or to nothing) is not.
        let _id = IsolatedGitIdentityGuard::with_global_email();
        let root = temp_root("import-symlinks");
        let course = root.join("Biology");
        fs::create_dir_all(course.join("Unit 2")).unwrap();
        fs::write(course.join("data.bin"), b"bytes").unwrap();
        std::os::unix::fs::symlink("data.bin", course.join("linked.pdf")).unwrap();
        std::os::unix::fs::symlink("Unit 2", course.join("dirlink.pdf")).unwrap();
        std::os::unix::fs::symlink("nowhere", course.join("dangling.pdf")).unwrap();
        let picks = [
            inbox_file(&root, "linked.pdf", b"%PDF-l"),
            inbox_file(&root, "dirlink.pdf", b"%PDF-d"),
            inbox_file(&root, "dangling.pdf", b"%PDF-g"),
        ];
        let picks: Vec<&str> = picks.iter().map(String::as_str).collect();

        let imported = run_import(&root, "Biology", &picks, None).unwrap();

        assert_eq!(imported, vec!["linked-2.pdf", "dirlink-2.pdf", "dangling-2.pdf"]);
        assert_eq!(flags_of(&root, "Biology/linked-2.pdf"), only(|f| f.auto_name = true));
        assert_eq!(flags_of(&root, "Biology/dirlink-2.pdf"), no_flags());
        assert_eq!(flags_of(&root, "Biology/dangling-2.pdf"), no_flags());
        assert_eq!(fs::read(course.join("data.bin")).unwrap(), b"bytes");
    }

    #[test]
    fn import_update_writes_a_new_file_and_renames_it_over_the_stored_one() {
        let _id = IsolatedGitIdentityGuard::with_global_email();
        let root = digested_library("import-update-rename");
        let course = root.join("Biology");
        // A second name for the stored file's inode: an in-place write would change it too.
        fs::hard_link(course.join("lecture.pdf"), course.join("lecture.keep")).unwrap();
        let pick = inbox_file(&root, "lecture.pdf", b"%PDF-v2");

        choose(&root, &pick, "update").unwrap();

        assert_eq!(fs::read(course.join("lecture.pdf")).unwrap(), b"%PDF-v2");
        assert_eq!(fs::read(course.join("lecture.keep")).unwrap(), b"%PDF-v1");
        assert_eq!(temp_leftovers(&course), Vec::<String>::new());
    }

    #[cfg(unix)]
    #[test]
    fn import_update_with_a_source_that_cannot_be_read_leaves_the_stored_file_and_no_temp() {
        use std::os::unix::fs::PermissionsExt;
        let _id = IsolatedGitIdentityGuard::with_global_email();
        let root = digested_library("import-update-unreadable");
        let course = root.join("Biology");
        let pick = inbox_file(&root, "lecture.pdf", b"%PDF-v2");
        fs::set_permissions(&pick, fs::Permissions::from_mode(0o000)).unwrap();
        if fs::File::open(&pick).is_ok() {
            return; // running as root: every file can be read, so nothing fails here
        }

        let err = choose(&root, &pick, "update").unwrap_err();

        assert!(err.contains("lecture.pdf"), "{err}");
        assert_eq!(fs::read(course.join("lecture.pdf")).unwrap(), b"%PDF-v1");
        assert_eq!(temp_leftovers(&course), Vec::<String>::new());
        assert_eq!(flags_of(&root, "Biology/lecture.pdf"), no_flags());
        fs::set_permissions(&pick, fs::Permissions::from_mode(0o644)).unwrap();
    }

    #[test]
    fn copy_new_never_writes_over_an_existing_file() {
        let root = temp_root("copy-new-exists");
        let src = root.join("src.pdf");
        let dest = root.join("dest.pdf");
        fs::write(&src, b"%PDF-picked").unwrap();
        fs::write(&dest, b"%PDF-theirs").unwrap();

        let err = copy_new(&src, &dest).unwrap_err();

        assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read(&dest).unwrap(), b"%PDF-theirs");
        // A name nothing has yet is written, with the bytes of the source.
        let free = root.join("free.pdf");
        copy_new(&src, &free).unwrap();
        assert_eq!(fs::read(&free).unwrap(), b"%PDF-picked");
    }

    #[test]
    fn copy_new_removes_the_file_it_created_when_the_copy_fails() {
        let root = temp_root("copy-new-fails");
        // A folder opens but can't be read, so the failure comes after the destination exists.
        let src = root.join("folder");
        fs::create_dir(&src).unwrap();
        let dest = root.join("dest.pdf");

        let err = copy_new(&src, &dest).unwrap_err();

        assert_ne!(err.kind(), std::io::ErrorKind::AlreadyExists);
        assert!(!dest.exists(), "a half-written copy was left behind");
    }

    #[test]
    fn copy_to_free_name_takes_the_lock_before_it_makes_the_next_name() {
        let root = temp_root("copy-free-name");
        let src = root.join("b.pdf");
        fs::write(&src, b"%PDF-picked").unwrap();
        let dir = root.join("class");
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("b.pdf"), b"%PDF-theirs").unwrap();
        let mut taken = HashSet::new();
        let mut asked = Vec::new();

        let (landed, moved) = copy_to_free_name(&src, dir.join("b.pdf"), &mut taken, &mut || {
            asked.push(dir.join("b-2.pdf").exists());
            Ok(())
        })
        .unwrap();

        assert_eq!((landed, moved), (dir.join("b-2.pdf"), true));
        // Asked once, and before `b-2.pdf` was made.
        assert_eq!(asked, vec![false]);
        assert_eq!(fs::read(dir.join("b.pdf")).unwrap(), b"%PDF-theirs");
        assert_eq!(fs::read(dir.join("b-2.pdf")).unwrap(), b"%PDF-picked");
        assert!(taken.contains("b.pdf"));
        // A free name needs no lock and is not moved.
        let (landed, moved) = copy_to_free_name(&src, dir.join("c.pdf"), &mut taken, &mut || {
            panic!("took the lock for a free name")
        })
        .unwrap();
        assert_eq!((landed, moved), (dir.join("c.pdf"), false));
    }

    #[test]
    fn copy_to_free_name_makes_nothing_when_the_lock_cannot_be_taken() {
        let root = temp_root("copy-free-name-busy");
        let src = root.join("b.pdf");
        fs::write(&src, b"%PDF-picked").unwrap();
        let dir = root.join("class");
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("b.pdf"), b"%PDF-theirs").unwrap();

        let err = copy_to_free_name(&src, dir.join("b.pdf"), &mut HashSet::new(), &mut || {
            Err("The library is busy. Try again in a moment.".to_string())
        })
        .unwrap_err();

        assert!(err.contains("library is busy"), "{err}");
        assert_eq!(fs::read(dir.join("b.pdf")).unwrap(), b"%PDF-theirs");
        assert!(!dir.join("b-2.pdf").exists());
    }

    #[test]
    fn copy_to_free_name_counts_up_past_names_that_are_taken_one_after_another() {
        let root = temp_root("copy-free-name-count");
        let src = root.join("b.pdf");
        fs::write(&src, b"%PDF-picked").unwrap();
        let dir = root.join("class");
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("b.pdf"), b"1").unwrap();
        fs::write(dir.join("b-2.pdf"), b"2").unwrap();
        // A link to nothing: `exists()` says no, but the name can't be created.
        #[cfg(unix)]
        std::os::unix::fs::symlink("nowhere", dir.join("b-3.pdf")).unwrap();

        let (landed, moved) =
            copy_to_free_name(&src, dir.join("b.pdf"), &mut HashSet::new(), &mut || Ok(())).unwrap();

        assert!(moved);
        let expected = if cfg!(unix) { "b-4.pdf" } else { "b-3.pdf" };
        assert_eq!(landed, dir.join(expected));
        assert_eq!(fs::read(dir.join("b.pdf")).unwrap(), b"1");
        assert_eq!(fs::read(dir.join("b-2.pdf")).unwrap(), b"2");
    }

    #[test]
    fn overwrite_via_temp_leaves_the_old_file_whole_and_no_temp_when_the_copy_fails_partway() {
        let root = temp_root("overwrite-fails");
        let dest = root.join("lecture.pdf");
        fs::write(&dest, b"%PDF-old").unwrap();

        let err = overwrite_via_temp(&dest, |temp| {
            fs::write(temp, b"%PDF-half")?;
            Err(std::io::Error::other("disk full"))
        })
        .unwrap_err();

        assert_eq!(err.to_string(), "disk full");
        assert_eq!(fs::read(&dest).unwrap(), b"%PDF-old");
        assert_eq!(temp_leftovers(&root), Vec::<String>::new());
        // A copy that works replaces the file whole.
        overwrite_via_temp(&dest, |temp| fs::write(temp, b"%PDF-new")).unwrap();
        assert_eq!(fs::read(&dest).unwrap(), b"%PDF-new");
        assert_eq!(temp_leftovers(&root), Vec::<String>::new());
    }

    #[test]
    fn overwrite_via_temp_removes_its_temp_when_the_rename_fails() {
        let root = temp_root("overwrite-rename-fails");
        // A folder with something in it can't be renamed over.
        let dest = root.join("lecture.pdf");
        fs::create_dir(&dest).unwrap();
        fs::write(dest.join("keep.txt"), b"keep").unwrap();

        let result = overwrite_via_temp(&dest, |temp| fs::write(temp, b"%PDF-new"));

        assert!(result.is_err());
        assert_eq!(fs::read(dest.join("keep.txt")).unwrap(), b"keep");
        assert_eq!(temp_leftovers(&root), Vec::<String>::new());
    }

    #[test]
    fn overwrite_via_temp_leaves_alone_a_file_it_did_not_make() {
        let root = temp_root("overwrite-not-ours");
        let dest = root.join("lecture.pdf");
        fs::write(&dest, b"%PDF-old").unwrap();
        let mut theirs = None;

        let result = overwrite_via_temp(&dest, |temp| {
            // Somebody else already has a file by this name.
            fs::write(temp, b"not ours")?;
            theirs = Some(temp.to_path_buf());
            Err(std::io::ErrorKind::AlreadyExists.into())
        });

        assert!(result.is_err());
        assert_eq!(fs::read(theirs.unwrap()).unwrap(), b"not ours");
        assert_eq!(fs::read(&dest).unwrap(), b"%PDF-old");
    }

    #[test]
    fn import_of_new_files_never_waits_for_the_repo_lock() {
        let _id = IsolatedGitIdentityGuard::with_global_email();
        let root = digested_library("import-no-lock-for-new-files");
        fs::create_dir_all(root.join(".git")).unwrap();
        let lock_path = jobs::repo_lock_path(&root).unwrap();
        fs::create_dir_all(lock_path.parent().unwrap()).unwrap();
        let held = fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)
            .unwrap();
        held.lock().unwrap();
        let fresh = inbox_file(&root, "fresh.pdf", b"%PDF-fresh");
        let is_busy = || false;
        let env = ImportEnv {
            remote: false,
            class_busy: &is_busy,
            repo_lock_timeout: Duration::from_millis(100),
            flags_lock_timeout: Duration::from_millis(100),
        };

        let imported = import_sources_in(
            root.to_str().unwrap(),
            "Biology",
            vec![fresh],
            None,
            &HashMap::new(),
            &env,
        )
        .unwrap();

        // A sync holds the lock, and a file nothing else has the name of goes in regardless.
        assert_eq!(imported, vec!["fresh.pdf"]);
        assert_eq!(fs::read(root.join("Biology/fresh.pdf")).unwrap(), b"%PDF-fresh");
        drop(held);
    }

    /// Run `import` while a sync holds the repo lock: the sync lets go only after it has run
    /// `pull`, so the import has planned from the library as it was before the pull and finds
    /// the pulled one once it gets the lock (C64).
    fn while_a_sync_pulls<T>(
        root: &Path,
        pull: impl FnOnce() + Send + 'static,
        import: impl FnOnce() -> T,
    ) -> T {
        fs::create_dir_all(root.join(".git")).unwrap();
        let lock_path = jobs::repo_lock_path(root).unwrap();
        fs::create_dir_all(lock_path.parent().unwrap()).unwrap();
        let sync = fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)
            .unwrap();
        sync.lock().unwrap();
        let pulling = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            pull();
            drop(sync);
        });
        let result = import();
        pulling.join().unwrap();
        result
    }

    /// Choose `choice` for `pick` while a sync pulls (see `while_a_sync_pulls`).
    fn choose_while_a_sync_pulls(
        root: &Path,
        pick: &str,
        choice: &str,
        pull: impl FnOnce() + Send + 'static,
    ) -> Result<Vec<String>, String> {
        while_a_sync_pulls(root, pull, || choose(root, pick, choice))
    }

    /// Choose `choice` for `pick`, counting how many times a picked file is read for its hash.
    fn choose_counting_hashes(
        root: &Path,
        pick: &str,
        choice: &str,
        hashes: &std::cell::Cell<usize>,
    ) -> Result<Vec<String>, String> {
        let is_busy = || false;
        let env = ImportEnv {
            remote: false,
            class_busy: &is_busy,
            repo_lock_timeout: Duration::from_secs(2),
            flags_lock_timeout: Duration::from_millis(200),
        };
        let counting = |path: &Path| {
            hashes.set(hashes.get() + 1);
            file_sha256(path)
        };
        import_sources_hashing(
            root.to_str().unwrap(),
            "Biology",
            vec![pick.to_string()],
            None,
            &HashMap::from([(pick.to_string(), choice.to_string())]),
            &env,
            &counting,
        )
    }

    #[test]
    fn import_reads_an_unchanged_picked_file_for_its_hash_once_across_both_plans() {
        let _id = IsolatedGitIdentityGuard::with_global_email();
        let root = digested_library("import-hash-once");
        let pick = inbox_file(&root, "lecture.pdf", b"%PDF-v2");
        let hashes = std::cell::Cell::new(0);

        // A sync holds the lock a while: the import plans, waits, and plans again.
        let imported = while_a_sync_pulls(&root, || {}, || {
            choose_counting_hashes(&root, &pick, "rebuild", &hashes)
        })
        .unwrap();

        assert_eq!(imported, vec!["lecture.pdf"]);
        assert_eq!(hashes.get(), 1, "the clashing file was hashed more than once");
    }

    #[test]
    fn import_reads_a_picked_file_that_changed_while_it_waited_for_the_lock_again() {
        let _id = IsolatedGitIdentityGuard::with_global_email();
        let root = digested_library("import-hash-changed");
        let course = root.join("Biology");
        let pick = inbox_file(&root, "lecture.pdf", b"%PDF-v2");
        let hashes = std::cell::Cell::new(0);
        let picked_path = PathBuf::from(&pick);

        // While the import waits, the file is saved again with the bytes that were digested
        // (the same length as before): the first hash is stale.
        let imported = while_a_sync_pulls(
            &root,
            move || fs::write(&picked_path, b"%PDF-v1").unwrap(),
            || choose_counting_hashes(&root, &pick, "rebuild", &hashes),
        )
        .unwrap();

        // It has the stored hash now: nothing is copied or flagged.
        assert_eq!(imported, Vec::<String>::new());
        assert_eq!(hashes.get(), 2);
        assert_eq!(fs::read(course.join("lecture.pdf")).unwrap(), b"%PDF-v1");
        assert_eq!(flags_of(&root, "Biology/lecture.pdf"), no_flags());
    }

    #[test]
    fn import_plans_again_once_it_holds_the_repo_lock_and_copies_no_file_a_pull_made_stored() {
        let _id = IsolatedGitIdentityGuard::with_global_email();
        let root = digested_library("import-replan-stored-hash");
        let course = root.join("Biology");
        let pick = inbox_file(&root, "lecture.pdf", b"%PDF-v2");
        // A collaborator digested exactly the picked bytes: the pull brings their manifest. Only
        // the manifest is pulled here, so a copy would show in the stored file.
        let pulled = root.clone();

        let imported = choose_while_a_sync_pulls(&root, &pick, "rebuild", move || {
            write_course_manifest(&pulled, "Biology", digested_manifest(HASH_V2));
        })
        .unwrap();

        // The file has the stored hash now: nothing is copied and nothing is flagged (I6).
        assert_eq!(imported, Vec::<String>::new());
        assert_eq!(fs::read(course.join("lecture.pdf")).unwrap(), b"%PDF-v1");
        assert_eq!(flags_of(&root, "Biology/lecture.pdf"), no_flags());
        assert_eq!(temp_leftovers(&course), Vec::<String>::new());
    }

    #[test]
    fn import_plans_again_once_it_holds_the_repo_lock_and_flags_no_source_a_pull_removed() {
        let _id = IsolatedGitIdentityGuard::with_global_email();
        let root = digested_library("import-replan-source-removed");
        let course = root.join("Biology");
        let pick = inbox_file(&root, "lecture.pdf", b"%PDF-v2");
        let pulled = root.clone();

        let imported = choose_while_a_sync_pulls(&root, &pick, "rebuild", move || {
            // A collaborator deleted the lecture and its source.
            fs::remove_file(pulled.join("Biology/lecture.pdf")).unwrap();
            fs::remove_file(pulled.join("Biology/digests/d.md")).unwrap();
            write_course_manifest(
                &pulled,
                "Biology",
                serde_json::json!({"version": 2, "records": [], "sources": {}}),
            );
        })
        .unwrap();

        // Nothing is stored under the name any more: the file comes in as a new one, with no
        // flag set on a source that is gone.
        assert_eq!(imported, vec!["lecture.pdf"]);
        assert_eq!(fs::read(course.join("lecture.pdf")).unwrap(), b"%PDF-v2");
        assert_eq!(flags_of(&root, "Biology/lecture.pdf"), no_flags());
        assert_eq!(temp_leftovers(&course), Vec::<String>::new());
    }

    #[test]
    fn overwrite_via_temp_names_its_temp_so_it_fits_the_file_name_limit() {
        // 255 bytes is the longest name a file can have on Linux and macOS.
        let root = temp_root("overwrite-temp-name-limit");
        let names = [
            format!("{}.pdf", "a".repeat(251)),
            // Three bytes a character: a cut at a fixed byte count would fall inside one.
            format!("{}.pdf", "€".repeat(83)),
        ];
        for name in names {
            assert!(name.len() <= 255);
            let dest = root.join(&name);
            fs::write(&dest, b"%PDF-old").unwrap();
            let mut temp_name = None;

            let result = overwrite_via_temp(&dest, |temp| {
                temp_name = Some(temp.file_name().unwrap().len());
                fs::write(temp, b"%PDF-new")
            });

            assert!(temp_name.unwrap() <= 255, "temp name of {} bytes", temp_name.unwrap());
            result.unwrap();
            assert_eq!(fs::read(&dest).unwrap(), b"%PDF-new");
            assert_eq!(temp_leftovers(&root), Vec::<String>::new());
        }
    }

    #[test]
    fn import_update_works_on_a_stored_source_with_a_name_near_the_file_name_limit() {
        let _id = IsolatedGitIdentityGuard::with_global_email();
        let root = digested_library("import-update-long-name");
        let course = root.join("Biology");
        let name = format!("{}.pdf", "a".repeat(225));
        fs::write(course.join(&name), b"%PDF-old").unwrap();
        let pick = inbox_file(&root, &name, b"%PDF-v2");

        let imported = choose(&root, &pick, "update").unwrap();

        assert_eq!(imported, vec![name.clone()]);
        assert_eq!(fs::read(course.join(&name)).unwrap(), b"%PDF-v2");
        assert_eq!(temp_leftovers(&course), Vec::<String>::new());
    }

    #[test]
    fn classify_import_refuses_with_a_remote_worker_and_asks_the_worker_otherwise() {
        assert_eq!(
            classify_import_blocked(true).as_deref(),
            Some("Not available with a remote worker yet")
        );
        assert_eq!(classify_import_blocked(false), None);

        let argv = build_classify_import_argv("/lib", "Biology", "/tmp/files.json", Some("Unit 2"))
            .unwrap();
        assert_eq!(
            argv,
            vec![
                "classify-import", "--root", "/lib", "--course", "Biology", "--subfolder",
                "Unit 2", "--files-file", "/tmp/files.json",
            ]
        );
        let argv = build_classify_import_argv("/lib", "Biology", "/tmp/files.json", None).unwrap();
        assert_eq!(
            argv,
            vec!["classify-import", "--root", "/lib", "--course", "Biology", "--files-file", "/tmp/files.json"]
        );
        assert!(build_classify_import_argv("/lib", "../x", "/tmp/f.json", None).is_err());
        assert!(build_classify_import_argv("/lib", "Biology", "/tmp/f.json", Some("study")).is_err());
    }

    #[test]
    fn classify_import_writes_the_paths_to_a_file_the_worker_reads_and_removes_it_after() {
        let paths = vec!["/a/one.pdf".to_string(), "/b/Zwei ä.docx".to_string()];
        let file = write_files_list(&paths).unwrap();
        let text = fs::read_to_string(&file.0).unwrap();
        assert_eq!(
            serde_json::from_str::<Vec<String>>(&text).unwrap(),
            paths
        );
        let path = file.0.clone();
        drop(file);
        assert!(!path.exists());
    }

    // ---- the flags file the worker also writes (source_flags.py) ---------------------------

    // The two constants below are the bytes the worker's own `source_flags.py` writes, not a
    // hand-written copy of its format. They came from running the real module from the
    // repository root:
    //
    //   cd python && uv run python - <<'PY'
    //   import subprocess, tempfile
    //   from pathlib import Path
    //   from arbor_worker import source_flags as sf
    //   with tempfile.TemporaryDirectory() as d:
    //       root = Path(d)
    //       subprocess.run(["git", "init", "-q", d], check=True)
    //       subprocess.run(["git", "-C", d, "config", "user.email", "a@example.com"], check=True)
    //       sf.set_flag(root, "Biology/week3/notes.pdf", "auto_name")
    //       sf.set_flag(root, "Biology/zeta.docx", "rebuild")
    //       sf.set_flag(root, "Biology/week3/notes.pdf", "replace_pending")
    //       sf.set_flag(root, "Biology/Café é.pdf", "auto_name")
    //       sf.set_flag(root, "Biology/😀 notes.pdf", "rebuild")
    //       sf.set_flag(root, "Biology/del\x7f.pdf", "replace_pending")
    //       print(sf.flags_path(root).read_text(encoding="utf-8"), end="")   # PYTHON_FLAGS_FILE
    //       sf.clear_flag(root, "Biology/zeta.docx", "rebuild")
    //       print(sf.flags_path(root).read_text(encoding="utf-8"), end="")   # ..._AFTER_CLEAR
    //   PY
    //
    // Python escapes every character outside printable ASCII (`\u00e9`, a surrogate pair for
    // the emoji, `\u007f` for DEL), sorts the keys by code point and ends with a newline.
    const PYTHON_FLAGS_FILE: &str = r#"{
  "Biology/Caf\u00e9 \u00e9.pdf": {
    "auto_name": true,
    "rebuild": false,
    "replace_pending": false
  },
  "Biology/del\u007f.pdf": {
    "auto_name": false,
    "rebuild": false,
    "replace_pending": true
  },
  "Biology/week3/notes.pdf": {
    "auto_name": true,
    "rebuild": false,
    "replace_pending": true
  },
  "Biology/zeta.docx": {
    "auto_name": false,
    "rebuild": true,
    "replace_pending": false
  },
  "Biology/\ud83d\ude00 notes.pdf": {
    "auto_name": false,
    "rebuild": true,
    "replace_pending": false
  }
}
"#;
    /// The same file after the worker's `clear_flag(.., "Biology/zeta.docx", "rebuild")`.
    const PYTHON_FLAGS_FILE_AFTER_CLEAR: &str = r#"{
  "Biology/Caf\u00e9 \u00e9.pdf": {
    "auto_name": true,
    "rebuild": false,
    "replace_pending": false
  },
  "Biology/del\u007f.pdf": {
    "auto_name": false,
    "rebuild": false,
    "replace_pending": true
  },
  "Biology/week3/notes.pdf": {
    "auto_name": true,
    "rebuild": false,
    "replace_pending": true
  },
  "Biology/\ud83d\ude00 notes.pdf": {
    "auto_name": false,
    "rebuild": true,
    "replace_pending": false
  }
}
"#;

    fn flags_root(label: &str) -> PathBuf {
        let root = temp_root(label);
        let path = source_flags::flags_path(root.to_str().unwrap()).unwrap();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        root
    }

    fn rust_update(
        root: &Path,
        source: &str,
        change: impl FnOnce(&mut source_flags::SourceFlags),
    ) -> Result<(), String> {
        source_flags::update_flags_within(
            root.to_str().unwrap(),
            source,
            change,
            Duration::from_millis(200),
        )
        .map(|_| ())
    }

    #[test]
    fn source_flags_round_trip_a_file_the_worker_wrote() {
        let _id = IsolatedGitIdentityGuard::with_global_email();
        let root = flags_root("flags-python");
        let path = source_flags::flags_path(root.to_str().unwrap()).unwrap();
        assert!(path.ends_with(".arbor/users/global-only@example.com/local/source-flags.json"));
        fs::write(&path, PYTHON_FLAGS_FILE).unwrap();

        assert_eq!(
            flags_of(&root, "Biology/week3/notes.pdf"),
            source_flags::SourceFlags { auto_name: true, rebuild: false, replace_pending: true }
        );
        assert_eq!(flags_of(&root, "Biology/zeta.docx"), only(|f| f.rebuild = true));
        assert_eq!(flags_of(&root, "Biology/other.pdf"), no_flags());
        // The keys Python escaped (`\u00e9`, a surrogate pair, `\u007f`) read back as the names.
        assert_eq!(flags_of(&root, "Biology/Café é.pdf"), only(|f| f.auto_name = true));
        assert_eq!(flags_of(&root, "Biology/😀 notes.pdf"), only(|f| f.rebuild = true));
        assert_eq!(flags_of(&root, "Biology/del\u{7f}.pdf"), only(|f| f.replace_pending = true));

        // A write that changes nothing leaves the worker's bytes alone.
        rust_update(&root, "Biology/zeta.docx", |f| f.rebuild = true).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), PYTHON_FLAGS_FILE);
        // Clearing the last flag of an entry drops it, in the worker's exact format.
        rust_update(&root, "Biology/zeta.docx", |f| f.rebuild = false).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), PYTHON_FLAGS_FILE_AFTER_CLEAR);
        // The other entry, and its two flags, survived.
        assert_eq!(
            flags_of(&root, "Biology/week3/notes.pdf"),
            source_flags::SourceFlags { auto_name: true, rebuild: false, replace_pending: true }
        );
    }

    #[test]
    fn source_flags_write_the_file_the_worker_writes() {
        let _id = IsolatedGitIdentityGuard::with_global_email();
        let root = flags_root("flags-rust");
        let path = source_flags::flags_path(root.to_str().unwrap()).unwrap();

        rust_update(&root, "Biology/week3/notes.pdf", |f| f.auto_name = true).unwrap();
        rust_update(&root, "Biology/zeta.docx", |f| f.rebuild = true).unwrap();
        rust_update(&root, "Biology/week3/notes.pdf", |f| f.replace_pending = true).unwrap();
        rust_update(&root, "Biology/Café é.pdf", |f| f.auto_name = true).unwrap();
        rust_update(&root, "Biology/😀 notes.pdf", |f| f.rebuild = true).unwrap();
        rust_update(&root, "Biology/del\u{7f}.pdf", |f| f.replace_pending = true).unwrap();

        // Byte for byte what the worker's `set_flag` calls leave (`PYTHON_FLAGS_FILE`): keys
        // sorted, two-space indent, every character outside printable ASCII escaped as
        // `\uXXXX` (a surrogate pair above U+FFFF), a trailing newline.
        assert_eq!(fs::read_to_string(&path).unwrap(), PYTHON_FLAGS_FILE);
        rust_update(&root, "Biology/zeta.docx", |f| f.rebuild = false).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), PYTHON_FLAGS_FILE_AFTER_CLEAR);
    }

    #[test]
    fn source_flags_a_write_keeps_the_other_keys_and_entries_set_meanwhile() {
        let _id = IsolatedGitIdentityGuard::with_global_email();
        let root = flags_root("flags-keep");
        rust_update(&root, "Biology/a.pdf", |f| f.auto_name = true).unwrap();
        rust_update(&root, "Biology/b.pdf", |f| f.rebuild = true).unwrap();
        // Another writer set `replace_pending` on the first entry after we read it.
        rust_update(&root, "Biology/a.pdf", |f| f.replace_pending = true).unwrap();
        // This writer re-reads under the lock, so its own change cannot drop that key.
        rust_update(&root, "Biology/a.pdf", |f| f.rebuild = true).unwrap();

        assert_eq!(
            flags_of(&root, "Biology/a.pdf"),
            source_flags::SourceFlags { auto_name: true, rebuild: true, replace_pending: true }
        );
        assert_eq!(flags_of(&root, "Biology/b.pdf"), only(|f| f.rebuild = true));
    }

    #[test]
    fn source_flags_an_entry_with_every_flag_false_is_removed_and_a_missing_file_reads_as_none() {
        let _id = IsolatedGitIdentityGuard::with_global_email();
        let root = flags_root("flags-empty");
        let path = source_flags::flags_path(root.to_str().unwrap()).unwrap();
        assert_eq!(flags_of(&root, "Biology/a.pdf"), no_flags());
        assert!(!path.exists());

        rust_update(&root, "Biology/a.pdf", |f| f.auto_name = true).unwrap();
        rust_update(&root, "Biology/a.pdf", |f| f.auto_name = false).unwrap();

        assert_eq!(fs::read_to_string(&path).unwrap(), "{}\n");
        // Clearing a flag that is not there writes nothing, not even the file.
        let other = flags_root("flags-no-write");
        rust_update(&other, "Biology/a.pdf", |_| {}).unwrap();
        let other_path = source_flags::flags_path(other.to_str().unwrap()).unwrap();
        assert!(!other_path.exists());
    }

    #[test]
    fn source_flags_refuse_to_rewrite_a_damaged_file() {
        let _id = IsolatedGitIdentityGuard::with_global_email();
        let root = flags_root("flags-damaged");
        let path = source_flags::flags_path(root.to_str().unwrap()).unwrap();
        for damaged in ["not json", "[1, 2]", ""] {
            fs::write(&path, damaged).unwrap();
            let err = rust_update(&root, "Biology/a.pdf", |f| f.auto_name = true).unwrap_err();
            assert!(err.contains("damaged"), "{damaged:?}: {err}");
            assert_eq!(fs::read_to_string(&path).unwrap(), damaged);
            // A reader treats it as empty.
            assert_eq!(flags_of(&root, "Biology/a.pdf"), no_flags());
        }
    }

    #[test]
    fn source_flags_fail_without_changing_anything_when_the_lock_stays_held() {
        let _id = IsolatedGitIdentityGuard::with_global_email();
        let root = flags_root("flags-locked");
        let path = source_flags::flags_path(root.to_str().unwrap()).unwrap();
        fs::write(&path, PYTHON_FLAGS_FILE).unwrap();
        let held = fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(path.with_file_name("source-flags.lock"))
            .unwrap();
        held.lock().unwrap();

        let started = std::time::Instant::now();
        let err = rust_update(&root, "Biology/a.pdf", |f| f.auto_name = true).unwrap_err();

        assert_eq!(err, FLAGS_FAILED);
        assert!(started.elapsed() >= Duration::from_millis(200), "gave up before the timeout");
        assert_eq!(fs::read_to_string(&path).unwrap(), PYTHON_FLAGS_FILE);
        drop(held);
        rust_update(&root, "Biology/a.pdf", |f| f.auto_name = true).unwrap();
        assert_eq!(flags_of(&root, "Biology/a.pdf"), only(|f| f.auto_name = true));
    }

    // ---- lecture commands (RFC I5, I8, I9, D23, Q71, Q80, Q94, Q149, Q150, Q167, Q218) ---------

    #[derive(Default)]
    struct EventLog(std::sync::Mutex<Vec<(String, serde_json::Value)>>);

    impl jobs::EventSink for EventLog {
        fn send(&self, event: &str, payload: serde_json::Value) {
            self.0.lock().unwrap().push((event.to_string(), payload));
        }
    }

    impl EventLog {
        fn names(&self) -> Vec<String> {
            self.0.lock().unwrap().iter().map(|(name, _)| name.clone()).collect()
        }
    }

    type FakeWorker<'a> = &'a (dyn Fn(&[&str], Duration) -> Result<WorkerOutput, String> + Sync);

    /// The scheduler a command registers with, an event log, and what ending a command let go.
    struct LectureHarness {
        hub: JobHub,
        events: EventLog,
        advanced: std::sync::Mutex<Vec<jobs::Next>>,
        repo_lock_timeout: Duration,
    }

    impl LectureHarness {
        fn new() -> Self {
            Self::with_cap(3)
        }

        fn with_cap(cap: usize) -> Self {
            LectureHarness {
                hub: JobHub::new(cap),
                events: EventLog::default(),
                advanced: std::sync::Mutex::new(Vec::new()),
                repo_lock_timeout: Duration::from_secs(2),
            }
        }

        fn run<T>(&self, remote: bool, worker: FakeWorker, f: impl FnOnce(&LectureEnv) -> T) -> T {
            let advance = |next: jobs::Next| self.advanced.lock().unwrap().push(next);
            let env = LectureEnv {
                remote,
                hub: &self.hub,
                sink: &self.events,
                advance: &advance,
                run_worker: &worker,
                repo_lock_timeout: self.repo_lock_timeout,
                flags_lock_timeout: Duration::from_millis(200),
            };
            f(&env)
        }

        /// The ticket of a digest job of `course` in `root`.
        fn job_ticket(id: &str, root: &str, course: &str) -> JobTicket {
            JobTicket {
                id: id.into(),
                scope: JobScope::Class { root: root.into(), course: course.into() },
                selected_at: jobs::now_nanos(),
                kind: JobKind::Update,
                trigger: JobTrigger::Manual,
            }
        }

        /// A digest job of `course` in `root`, handed to the scheduler as `start_update` does.
        fn submit_job(&self, id: &str, root: &str, course: &str) -> Admit {
            let ticket = Self::job_ticket(id, root, course);
            let spec = LaunchSpec::Update {
                root: root.into(),
                model: "m".into(),
                provider: "fake".into(),
                selections: vec![],
                courses: vec![course.into()],
                trigger: JobTrigger::Manual,
                transport: WorkerTransport::Local,
            };
            self.hub.submit(ticket, spec, &self.events)
        }

        fn busy(&self, root: &str) -> bool {
            self.hub.read(|s| s.is_active_for(root, None))
        }

        fn launched(&self) -> Vec<String> {
            self.advanced
                .lock()
                .unwrap()
                .iter()
                .flat_map(|next| next.launch.iter().map(|t| t.id.clone()))
                .collect()
        }
    }

    fn worker_ok(json: &str) -> WorkerOutput {
        WorkerOutput { stdout: format!("{json}\n"), stderr: String::new(), code: Some(0) }
    }

    fn worker_refused(line: &str) -> WorkerOutput {
        WorkerOutput { stdout: String::new(), stderr: format!("{line}\n"), code: Some(1) }
    }

    /// A class with a digested `lecture.pdf`, in a library with a `.git` directory (the repo
    /// lock and the jobs-running marker live in it).
    fn lecture_library(label: &str) -> (PathBuf, String) {
        let root = digested_library(label);
        fs::create_dir_all(root.join(".git")).unwrap();
        let root_s = root.to_str().unwrap().to_string();
        (root, root_s)
    }

    const REPLACE_ANSWER: &str =
        r#"{"digest_file":"digests/d.md","removed":{"cards":2,"questions":1,"nodes":1,"progress":3}}"#;
    const REMOTE_MESSAGE: &str = "Not available with a remote worker yet";
    const REPLACE_BUSY: &str = "A job is running in this library. Replace the lecture when it finishes.";

    fn unreachable_worker(_: &[&str], _: Duration) -> Result<WorkerOutput, String> {
        panic!("the worker must not run");
    }

    fn reading_entries(root_s: &str) -> Vec<String> {
        let state = reading_state::read_reading_state_sync(root_s).unwrap();
        let mut keys: Vec<String> = state.as_object().unwrap().keys().cloned().collect();
        keys.sort();
        keys
    }

    #[test]
    fn replace_lecture_removes_the_reading_state_entry_then_runs_the_worker_command() {
        let _id = IsolatedGitIdentityGuard::with_global_email();
        let (_root, root_s) = lecture_library("replace-order");
        reading_state::write_reading_state_sync(&root_s, "Biology/digests/d.md".into(), 0.95).unwrap();
        reading_state::write_reading_state_sync(&root_s, "Biology/digests/e.md".into(), 0.5).unwrap();
        let h = LectureHarness::new();
        let calls = std::sync::Mutex::new(Vec::<Vec<String>>::new());
        let entries_when_it_ran = std::sync::Mutex::new(Vec::<String>::new());
        let worker = |args: &[&str], _: Duration| {
            calls.lock().unwrap().push(args.iter().map(|a| a.to_string()).collect());
            *entries_when_it_ran.lock().unwrap() = reading_entries(&root_s);
            Ok(worker_ok(REPLACE_ANSWER))
        };

        // The library-wide ID the digest list carries is as good as the class-relative key.
        let result = h
            .run(false, &worker, |env| replace_lecture_in(env, &root_s, "Biology", "Biology/digests/d.md"))
            .unwrap();

        assert_eq!(
            result,
            ReplaceLectureResult {
                digest_file: "digests/d.md".into(),
                removed: ReplaceRemoved { cards: 2, questions: 1, nodes: 1, progress: 3 },
            }
        );
        let expected: Vec<String> =
            ["replace-lecture", "--root", &root_s, "--course", "Biology", "--digest", "digests/d.md"]
                .iter()
                .map(|a| a.to_string())
                .collect();
        assert_eq!(*calls.lock().unwrap(), vec![expected]);
        assert_eq!(
            *entries_when_it_ran.lock().unwrap(),
            vec!["Biology/digests/e.md".to_string()],
            "the entry was already gone when the worker ran, and another lecture's is kept"
        );
        assert_eq!(reading_entries(&root_s), vec!["Biology/digests/e.md".to_string()]);
    }

    #[test]
    fn replace_lecture_accepts_the_class_relative_digest_key_and_refuses_other_paths() {
        let _id = IsolatedGitIdentityGuard::with_global_email();
        let (_root, root_s) = lecture_library("replace-keys");
        let h = LectureHarness::new();
        let worker = |args: &[&str], _: Duration| {
            assert_eq!(args.last().copied(), Some("digests/d.md"));
            Ok(worker_ok(REPLACE_ANSWER))
        };
        h.run(false, &worker, |env| replace_lecture_in(env, &root_s, "Biology", "digests/d.md")).unwrap();
        for bad in [
            "../d.md", "/abs/d.md", "Chemistry/digests/d.md", "digests/d.txt", "digests/../d.md",
            "d.md", "",
        ] {
            let err = h
                .run(false, &unreachable_worker, |env| replace_lecture_in(env, &root_s, "Biology", bad))
                .unwrap_err();
            assert!(err.starts_with("Invalid"), "{bad}: {err}");
        }
        assert!(h
            .run(false, &unreachable_worker, |env| replace_lecture_in(env, &root_s, "../x", "digests/d.md"))
            .is_err());
        assert!(!h.busy(&root_s), "a refused call registers nothing");
    }

    #[test]
    fn replace_lecture_is_refused_while_any_job_runs_or_waits_in_the_library() {
        let _id = IsolatedGitIdentityGuard::with_global_email();
        let (_root, root_s) = lecture_library("replace-busy");
        reading_state::write_reading_state_sync(&root_s, "Biology/digests/d.md".into(), 0.95).unwrap();
        let h = LectureHarness::new();
        let ask = |h: &LectureHarness| {
            h.run(false, &unreachable_worker, |env| replace_lecture_in(env, &root_s, "Biology", "digests/d.md"))
        };

        // A job running in another class of the same library is enough: the rule is library-wide.
        assert_eq!(h.submit_job("running", &root_s, "Chemistry"), Admit::Started);
        assert_eq!(ask(&h).unwrap_err(), REPLACE_BUSY);
        assert_eq!(
            reading_entries(&root_s),
            vec!["Biology/digests/d.md".to_string()],
            "a refused Replace clears nothing"
        );
        // A refused command is not queued and announces nothing.
        assert!(!h.events.names().iter().any(|n| n == "arbor://job-queued"), "{:?}", h.events.names());
        assert_eq!(h.hub.queued_tickets().len(), 0);

        // A job that only waits refuses it too (the cap is full with a job of another library).
        let h = LectureHarness::with_cap(1);
        let other = temp_root("replace-busy-other");
        assert_eq!(h.submit_job("elsewhere", other.to_str().unwrap(), "Bio"), Admit::Started);
        assert!(matches!(h.submit_job("waiting", &root_s, "Chemistry"), Admit::Queued { .. }));
        assert_eq!(ask(&h).unwrap_err(), REPLACE_BUSY);
        assert_eq!(h.hub.queued_tickets().len(), 1, "the waiting job is still the only one waiting");
    }

    #[test]
    fn a_job_queued_behind_a_library_command_logs_that_it_waits_for_the_library_change() {
        // A digest job whose class is free still waits for a Replace, New lecture or auto-names
        // run: its log must not say it waits for its own class.
        let root = temp_root("queued-line");
        let root_s = root.to_str().unwrap();
        let h = LectureHarness::new();
        let (command, placeholder) = crate::job_scheduler::library_command("cmd".into(), root_s, jobs::now_nanos());
        assert_eq!(h.hub.submit(command, placeholder, &h.events), Admit::Started);
        assert!(matches!(h.submit_job("waiting", root_s, "Bio"), Admit::Queued { .. }));
        let waiting = LectureHarness::job_ticket("waiting", root_s, "Bio");
        assert_eq!(
            h.hub.read(|s| queued_log_line(s, &waiting, "Bio")),
            "Queued: starts when the library change in progress finishes."
        );

        // The control: behind another job of its own class it still names that class.
        let h = LectureHarness::new();
        assert_eq!(h.submit_job("first", root_s, "Bio"), Admit::Started);
        assert!(matches!(h.submit_job("second", root_s, "Bio"), Admit::Queued { .. }));
        let second = LectureHarness::job_ticket("second", root_s, "Bio");
        assert_eq!(h.hub.read(|s| queued_log_line(s, &second, "Bio")), "Queued: starts when Bio finishes.");
    }

    #[test]
    fn replace_lecture_registers_a_library_wide_job_while_the_worker_runs() {
        let _id = IsolatedGitIdentityGuard::with_global_email();
        let (_root, root_s) = lecture_library("replace-registers");
        let h = LectureHarness::new();
        let seen = std::sync::Mutex::new(None::<(bool, bool, bool, Admit)>);
        let worker = |_: &[&str], _: Duration| {
            let marker = jobs::jobs_running_marker_path(Path::new(&root_s)).unwrap();
            *seen.lock().unwrap() = Some((
                h.hub.read(|s| s.is_active_for(&root_s, None)),
                h.hub.read(|s| s.is_active_for(&root_s, Some("Chemistry"))),
                marker.is_file(),
                // A digest job asked for between the check and the end of the command waits.
                h.submit_job("digest", &root_s, "Chemistry"),
            ));
            Ok(worker_ok(REPLACE_ANSWER))
        };

        h.run(false, &worker, |env| replace_lecture_in(env, &root_s, "Biology", "digests/d.md")).unwrap();

        let (active, active_for_other_class, marker, digest) = seen.lock().unwrap().take().unwrap();
        assert!(active && active_for_other_class, "the command holds the whole library");
        assert!(
            !marker,
            "no jobs-running marker: the worker would read it as a job and rename nothing"
        );
        assert_eq!(digest, Admit::Queued { ahead: 0 });
        assert_eq!(
            h.launched(),
            vec!["digest".to_string()],
            "ending the command starts the job that waited"
        );
    }

    #[test]
    fn a_lecture_command_ends_its_registration_when_the_worker_refuses_or_fails() {
        let _id = IsolatedGitIdentityGuard::with_global_email();
        let (_root, root_s) = lecture_library("replace-refused");
        let h = LectureHarness::new();
        let refuse = |_: &[&str], _: Duration| {
            Ok(worker_refused("This file has more than one lecture. Delete the extra lecture's file first"))
        };
        let err = h
            .run(false, &refuse, |env| replace_lecture_in(env, &root_s, "Biology", "digests/d.md"))
            .unwrap_err();
        assert_eq!(
            err, "This file has more than one lecture. Delete the extra lecture's file first",
            "a refusal is the worker's one line, with no prefix"
        );
        assert!(!h.busy(&root_s), "the library is free again");

        let crash = |_: &[&str], _: Duration| Err("worker timed out after 120s: replace-lecture".to_string());
        let err = h
            .run(false, &crash, |env| replace_lecture_in(env, &root_s, "Biology", "digests/d.md"))
            .unwrap_err();
        assert_eq!(err, "worker timed out after 120s: replace-lecture");
        assert!(!h.busy(&root_s));
        let ok = |_: &[&str], _: Duration| Ok(worker_ok(REPLACE_ANSWER));
        h.run(false, &ok, |env| replace_lecture_in(env, &root_s, "Biology", "digests/d.md")).unwrap();
    }

    #[test]
    fn a_lecture_command_waits_for_the_repo_lock_before_the_worker_runs() {
        let (_root, root_s) = lecture_library("command-repo-lock");
        let h = LectureHarness::new();
        let ran = std::sync::atomic::AtomicBool::new(false);
        let worker = |_: &[&str], _: Duration| {
            ran.store(true, std::sync::atomic::Ordering::SeqCst);
            Ok(worker_ok("[]"))
        };
        // A sync that began before the command holds the repo lock.
        let sync = hold_repo_lock(Path::new(&root_s), Duration::from_secs(1)).unwrap();
        std::thread::scope(|scope| {
            let command = scope.spawn(|| h.run(false, &worker, |env| apply_auto_names_in(env, &root_s)));
            std::thread::sleep(Duration::from_millis(400));
            assert!(!ran.load(std::sync::atomic::Ordering::SeqCst), "it waits for the sync");
            assert!(h.busy(&root_s), "and it is registered while it waits, so no job starts");
            drop(sync);
            assert_eq!(command.join().unwrap().unwrap(), AutoNamesResult::default());
        });
        assert!(ran.load(std::sync::atomic::Ordering::SeqCst));

        // A sync that stays running past the wait fails the command and runs nothing.
        let mut h = LectureHarness::new();
        h.repo_lock_timeout = Duration::from_millis(200);
        ran.store(false, std::sync::atomic::Ordering::SeqCst);
        let _stuck = hold_repo_lock(Path::new(&root_s), Duration::from_secs(1)).unwrap();
        let err = h.run(false, &worker, |env| apply_auto_names_in(env, &root_s)).unwrap_err();
        assert_eq!(err, "The library is busy. Try again in a moment.");
        assert!(!ran.load(std::sync::atomic::Ordering::SeqCst));
        assert!(!h.busy(&root_s));
    }

    #[test]
    fn replace_lecture_keeps_the_reading_state_when_the_repo_lock_wait_times_out() {
        let _id = IsolatedGitIdentityGuard::with_global_email();
        let (_root, root_s) = lecture_library("replace-lock-timeout");
        reading_state::write_reading_state_sync(&root_s, "Biology/digests/d.md".into(), 0.95).unwrap();
        let mut h = LectureHarness::new();
        h.repo_lock_timeout = Duration::from_millis(200);

        // A sync that stays running past the wait: nothing was replaced, so nothing is cleared.
        let stuck = hold_repo_lock(Path::new(&root_s), Duration::from_secs(1)).unwrap();
        let err = h
            .run(false, &unreachable_worker, |env| replace_lecture_in(env, &root_s, "Biology", "digests/d.md"))
            .unwrap_err();

        assert_eq!(err, "The library is busy. Try again in a moment.");
        assert_eq!(
            reading_entries(&root_s),
            vec!["Biology/digests/d.md".to_string()],
            "the lecture is still marked read"
        );
        assert!(!h.busy(&root_s));
        drop(stuck);
    }

    #[test]
    fn replace_lecture_clears_the_reading_state_only_once_the_repo_lock_is_won() {
        let _id = IsolatedGitIdentityGuard::with_global_email();
        let (_root, root_s) = lecture_library("replace-lock-wait");
        reading_state::write_reading_state_sync(&root_s, "Biology/digests/d.md".into(), 0.95).unwrap();
        let h = LectureHarness::new();
        let ran = std::sync::atomic::AtomicBool::new(false);
        let worker = |_: &[&str], _: Duration| {
            ran.store(true, std::sync::atomic::Ordering::SeqCst);
            Ok(worker_ok(REPLACE_ANSWER))
        };
        let sync = hold_repo_lock(Path::new(&root_s), Duration::from_secs(1)).unwrap();
        std::thread::scope(|scope| {
            let command = scope.spawn(|| {
                h.run(false, &worker, |env| replace_lecture_in(env, &root_s, "Biology", "digests/d.md"))
            });
            std::thread::sleep(Duration::from_millis(400));
            assert!(!ran.load(std::sync::atomic::Ordering::SeqCst), "it waits for the sync");
            assert_eq!(
                reading_entries(&root_s),
                vec!["Biology/digests/d.md".to_string()],
                "and clears nothing while it waits"
            );
            drop(sync);
            command.join().unwrap().unwrap();
        });
        assert!(ran.load(std::sync::atomic::Ordering::SeqCst));
        assert!(reading_entries(&root_s).is_empty(), "the entry went before the worker, as I5 orders");
    }

    #[test]
    fn a_command_ticket_that_somehow_queued_is_taken_out_again() {
        // `JobScheduler::submit` never queues a command (pinned by a scheduler test), so
        // `LibraryCommand::begin` cannot see `Admit::Queued` today. If it ever did, the ticket
        // must leave the queue: the caller has no registration to finish it with.
        let (_root, root_s) = lecture_library("command-queued");
        let h = LectureHarness::with_cap(1);
        let other = temp_root("command-queued-other");
        assert_eq!(h.submit_job("elsewhere", other.to_str().unwrap(), "Bio"), Admit::Started);
        assert!(matches!(h.submit_job("orphan", &root_s, "Chemistry"), Admit::Queued { .. }));

        h.run(false, &unreachable_worker, |env| withdraw_queued_command(env, "orphan"));

        assert_eq!(h.hub.queued_tickets().len(), 0, "the hub holds no orphan");
        assert!(h.hub.read(|s| s.running_ticket("elsewhere").is_some()), "other jobs are left alone");
    }

    #[test]
    fn split_source_runs_the_worker_command_and_returns_the_move() {
        let (_root, root_s) = lecture_library("split-args");
        let h = LectureHarness::new();
        let calls = std::sync::Mutex::new(Vec::<Vec<String>>::new());
        let worker = |args: &[&str], _: Duration| {
            calls.lock().unwrap().push(args.iter().map(|a| a.to_string()).collect());
            Ok(worker_ok(r#"{"from":"Biology/lecture.pdf","to":"Biology/lecture-2.pdf"}"#))
        };

        let result = h
            .run(false, &worker, |env| split_source_in(env, &root_s, "Biology", "Biology/lecture.pdf"))
            .unwrap();

        assert_eq!(
            result,
            SourceMove { from: "Biology/lecture.pdf".into(), to: "Biology/lecture-2.pdf".into() }
        );
        let expected: Vec<String> =
            ["split-source", "--root", &root_s, "--course", "Biology", "--path", "Biology/lecture.pdf"]
                .iter()
                .map(|a| a.to_string())
                .collect();
        assert_eq!(*calls.lock().unwrap(), vec![expected]);
        assert!(!h.busy(&root_s));
    }

    #[test]
    fn split_source_is_refused_while_a_job_runs_and_for_paths_outside_the_class() {
        let (_root, root_s) = lecture_library("split-refused");
        let h = LectureHarness::new();
        let ask = |h: &LectureHarness, path: &str| {
            h.run(false, &unreachable_worker, |env| split_source_in(env, &root_s, "Biology", path))
        };
        for bad in ["", "Biology", "Biology/", "/etc/passwd", "Biology/../x.pdf", "Chemistry/x.pdf", "x.pdf"] {
            assert_eq!(ask(&h, bad).unwrap_err(), "Invalid path", "{bad:?}");
        }
        assert_eq!(h.submit_job("running", &root_s, "Biology"), Admit::Started);
        assert_eq!(
            ask(&h, "Biology/lecture.pdf").unwrap_err(),
            "A job is running in this library. Try again when it finishes."
        );
    }

    #[test]
    fn split_source_passes_on_the_workers_one_line_refusal() {
        let (_root, root_s) = lecture_library("split-line");
        let h = LectureHarness::new();
        let worker = |_: &[&str], _: Duration| Ok(worker_refused("Invalid path: nope.pdf"));
        let err = h
            .run(false, &worker, |env| split_source_in(env, &root_s, "Biology", "Biology/nope.pdf"))
            .unwrap_err();
        assert_eq!(err, "Invalid path: nope.pdf");
    }

    #[test]
    fn apply_auto_names_does_nothing_while_a_job_runs() {
        let (_root, root_s) = lecture_library("auto-busy");
        let h = LectureHarness::new();
        assert_eq!(h.submit_job("running", &root_s, "Chemistry"), Admit::Started);
        let result = h.run(false, &unreachable_worker, |env| apply_auto_names_in(env, &root_s)).unwrap();
        assert_eq!(result, AutoNamesResult::default());
        assert_eq!(h.hub.queued_tickets().len(), 0, "it did not queue behind the job");
        assert!(h.hub.read(|s| s.running_ticket("running").is_some()), "the job runs on");
    }

    /// The library has an open sync-conflict session (`.arbor/sync-conflict.json`), which the hub
    /// reads, when a command registers, as a hold on the whole library.
    fn write_sync_conflict_marker(root: &Path) {
        fs::create_dir_all(root.join(".arbor")).unwrap();
        fs::write(root.join(".arbor/sync-conflict.json"), "{\"files\":[\"Biology/arbor-course.json\"]}")
            .unwrap();
    }

    /// After a command was refused for the hold: the hold is what the hub saw, and the command
    /// registered nothing and left nothing waiting.
    fn assert_held_and_unregistered(h: &LectureHarness, root_s: &str) {
        assert!(h.hub.read(|s| s.is_conflicted(root_s)), "the hub holds the library for the conflict");
        assert_eq!(h.hub.read(|s| s.running_in_library(root_s)), 0, "no command is registered");
        assert_eq!(h.hub.queued_tickets().len(), 0);
        assert!(h.launched().is_empty());
    }

    #[test]
    fn replace_lecture_is_refused_while_the_library_is_held_for_a_sync_conflict() {
        let _id = IsolatedGitIdentityGuard::with_global_email();
        let (root, root_s) = lecture_library("replace-conflict");
        reading_state::write_reading_state_sync(&root_s, "Biology/digests/d.md".into(), 0.95).unwrap();
        write_sync_conflict_marker(&root);
        let h = LectureHarness::new();

        let err = h
            .run(false, &unreachable_worker, |env| replace_lecture_in(env, &root_s, "Biology", "digests/d.md"))
            .unwrap_err();

        assert_eq!(err, REPLACE_BUSY, "a held library is busy, with the busy refusal's own words");
        assert_eq!(
            reading_entries(&root_s),
            vec!["Biology/digests/d.md".to_string()],
            "a refused Replace clears nothing and runs no worker"
        );
        assert_held_and_unregistered(&h, &root_s);
    }

    #[test]
    fn split_source_is_refused_while_the_library_is_held_for_a_sync_conflict() {
        let (root, root_s) = lecture_library("split-conflict");
        write_sync_conflict_marker(&root);
        let h = LectureHarness::new();

        let err = h
            .run(false, &unreachable_worker, |env| split_source_in(env, &root_s, "Biology", "Biology/lecture.pdf"))
            .unwrap_err();

        assert_eq!(err, "A job is running in this library. Try again when it finishes.");
        assert_held_and_unregistered(&h, &root_s);
    }

    #[test]
    fn apply_auto_names_does_nothing_while_the_library_is_held_for_a_sync_conflict() {
        let (root, root_s) = lecture_library("auto-conflict");
        write_sync_conflict_marker(&root);
        let h = LectureHarness::new();

        let result = h.run(false, &unreachable_worker, |env| apply_auto_names_in(env, &root_s)).unwrap();

        assert_eq!(result, AutoNamesResult::default(), "the same empty result as while a job runs");
        assert_held_and_unregistered(&h, &root_s);
    }

    #[test]
    fn keep_progress_is_not_stopped_by_a_sync_conflict_hold() {
        let _id = IsolatedGitIdentityGuard::with_global_email();
        let (root, root_s) = lecture_library("keep-conflict");
        rust_update(&root, "Biology/lecture.pdf", |f| f.replace_pending = true).unwrap();
        write_sync_conflict_marker(&root);
        let h = LectureHarness::new();
        // keep_progress registers nothing and calls no worker: the hold does not concern it.
        h.hub.hold_for_conflict(&root_s, &h.events);
        assert!(h.hub.read(|s| s.is_conflicted(&root_s)));

        h.run(false, &unreachable_worker, |env| keep_progress_in(env, &root_s, "Biology", "Biology/lecture.pdf"))
            .unwrap();

        assert_eq!(flags_of(&root, "Biology/lecture.pdf"), only(|f| f.rebuild = true));
    }

    #[test]
    fn a_lecture_command_runs_again_once_the_sync_conflict_is_resolved() {
        let (root, root_s) = lecture_library("auto-conflict-resolved");
        write_sync_conflict_marker(&root);
        let h = LectureHarness::new();
        let ran = std::sync::atomic::AtomicBool::new(false);
        let worker = |_: &[&str], _: Duration| {
            ran.store(true, std::sync::atomic::Ordering::SeqCst);
            Ok(worker_ok("[]"))
        };
        assert_eq!(
            h.run(false, &worker, |env| apply_auto_names_in(env, &root_s)).unwrap(),
            AutoNamesResult::default()
        );
        assert!(!ran.load(std::sync::atomic::Ordering::SeqCst), "held: no worker");

        fs::remove_file(root.join(".arbor/sync-conflict.json")).unwrap();
        let _next = h.hub.conflict_resolved(&root_s, &h.events);
        h.run(false, &worker, |env| apply_auto_names_in(env, &root_s)).unwrap();
        assert!(ran.load(std::sync::atomic::Ordering::SeqCst), "the hold is gone: the worker runs");
    }

    /// What the command can see of a sync that ended in a conflict while it waited for the lock.
    #[derive(Clone, Copy, Debug)]
    enum ConflictSigns {
        /// The sync wrote `.arbor/sync-conflict.json` and let go of the repo lock; the hub has
        /// not heard of it and reads the file when the command ends.
        SessionFileOnly,
        /// The hub was told of the conflict, and no session file is there to read.
        HubOnly,
        /// The session file is written and the hub was told, then the lock goes.
        Both,
    }

    const EVERY_CONFLICT_SIGN: [(&str, ConflictSigns); 3] = [
        ("session-file-only", ConflictSigns::SessionFileOnly),
        ("hub-only", ConflictSigns::HubOnly),
        ("both", ConflictSigns::Both),
    ];

    /// A committer's own sync (the Python `sync_after_commit` of a UI commit, one the scheduler
    /// does not track) holds the repo lock when `command` is admitted, so the command waits for
    /// it. The sync then ends in a conflict, showing `signs` of it, and lets go of the lock.
    fn run_while_a_committers_sync_ends_in_a_conflict<T: Send>(
        h: &LectureHarness,
        root: &Path,
        signs: ConflictSigns,
        command: impl FnOnce() -> T + Send,
    ) -> T {
        let root_s = root.to_str().unwrap();
        let sync_lock = hold_repo_lock(root, Duration::from_secs(1)).unwrap();
        std::thread::scope(|scope| {
            let running = scope.spawn(command);
            std::thread::sleep(Duration::from_millis(400));
            if matches!(signs, ConflictSigns::SessionFileOnly | ConflictSigns::Both) {
                write_sync_conflict_marker(root);
            }
            if matches!(signs, ConflictSigns::HubOnly | ConflictSigns::Both) {
                h.hub.hold_for_conflict(root_s, &h.events);
            }
            drop(sync_lock);
            running.join().unwrap()
        })
    }

    /// Replace was admitted (nothing held the library), waited for the repo lock a committer's
    /// sync held, and that sync ended in a conflict. It is refused as a Replace is under a
    /// conflict hold: with the busy words, the reading state kept and no worker run.
    fn replace_is_refused_when_the_sync_it_waited_for_conflicts(label: &str, signs: ConflictSigns) {
        let _id = IsolatedGitIdentityGuard::with_global_email();
        let (root, root_s) = lecture_library(label);
        reading_state::write_reading_state_sync(&root_s, "Biology/digests/d.md".into(), 0.95).unwrap();
        let mut h = LectureHarness::new();
        h.repo_lock_timeout = Duration::from_secs(5);
        let ran = std::sync::atomic::AtomicBool::new(false);
        let worker = |_: &[&str], _: Duration| {
            ran.store(true, std::sync::atomic::Ordering::SeqCst);
            Ok(worker_ok(REPLACE_ANSWER))
        };

        let result = run_while_a_committers_sync_ends_in_a_conflict(&h, &root, signs, || {
            h.run(false, &worker, |env| replace_lecture_in(env, &root_s, "Biology", "digests/d.md"))
        });

        assert_eq!(result.unwrap_err(), REPLACE_BUSY);
        assert!(!ran.load(std::sync::atomic::Ordering::SeqCst), "a held library runs no worker");
        assert_eq!(
            reading_entries(&root_s),
            vec!["Biology/digests/d.md".to_string()],
            "a refused Replace clears nothing"
        );
        assert_held_and_unregistered(&h, &root_s);
    }

    #[test]
    fn replace_lecture_is_refused_when_a_sync_it_waited_for_ends_in_a_conflict_the_hub_has_not_heard_of_yet() {
        replace_is_refused_when_the_sync_it_waited_for_conflicts(
            "replace-race-session-only",
            ConflictSigns::SessionFileOnly,
        );
    }

    #[test]
    fn replace_lecture_is_refused_when_a_sync_it_waited_for_ends_in_a_conflict_the_hub_already_holds() {
        replace_is_refused_when_the_sync_it_waited_for_conflicts("replace-race-both", ConflictSigns::Both);
    }

    #[test]
    fn replace_lecture_is_refused_when_only_the_hub_knows_of_the_conflict_its_sync_ended_in() {
        replace_is_refused_when_the_sync_it_waited_for_conflicts("replace-race-hub-only", ConflictSigns::HubOnly);
    }

    #[test]
    fn split_source_is_refused_when_a_sync_it_waited_for_ends_in_a_conflict() {
        for (name, signs) in EVERY_CONFLICT_SIGN {
            let label = format!("split-race-{name}");
            let (root, root_s) = lecture_library(&label);
            let mut h = LectureHarness::new();
            h.repo_lock_timeout = Duration::from_secs(5);
            let ran = std::sync::atomic::AtomicBool::new(false);
            let worker = |_: &[&str], _: Duration| {
                ran.store(true, std::sync::atomic::Ordering::SeqCst);
                Ok(worker_ok(r#"{"from":"Biology/lecture.pdf","to":"Biology/lecture-2.pdf"}"#))
            };

            let result = run_while_a_committers_sync_ends_in_a_conflict(&h, &root, signs, || {
                h.run(false, &worker, |env| split_source_in(env, &root_s, "Biology", "Biology/lecture.pdf"))
            });

            assert_eq!(
                result.unwrap_err(),
                "A job is running in this library. Try again when it finishes.",
                "{label}"
            );
            assert!(!ran.load(std::sync::atomic::Ordering::SeqCst), "{label}: a held library runs no worker");
            assert_held_and_unregistered(&h, &root_s);
        }
    }

    #[test]
    fn apply_auto_names_does_nothing_when_a_sync_it_waited_for_ends_in_a_conflict() {
        for (name, signs) in EVERY_CONFLICT_SIGN {
            let label = format!("auto-race-{name}");
            let (root, root_s) = lecture_library(&label);
            let mut h = LectureHarness::new();
            h.repo_lock_timeout = Duration::from_secs(5);
            let ran = std::sync::atomic::AtomicBool::new(false);
            let worker = |_: &[&str], _: Duration| {
                ran.store(true, std::sync::atomic::Ordering::SeqCst);
                Ok(worker_ok(r#"[{"from":"Biology/lecture-2.pdf","to":"Biology/Cells.pdf"}]"#))
            };

            let result = run_while_a_committers_sync_ends_in_a_conflict(&h, &root, signs, || {
                h.run(false, &worker, |env| apply_auto_names_in(env, &root_s))
            });

            assert_eq!(result.unwrap(), AutoNamesResult::default(), "{label}: the same empty result as under a hold");
            assert!(!ran.load(std::sync::atomic::Ordering::SeqCst), "{label}: a held library runs no worker");
            assert_held_and_unregistered(&h, &root_s);
        }
    }

    #[test]
    fn a_lecture_command_still_runs_when_the_sync_it_waited_for_ends_clean() {
        // The control for the three above: the same wait, and a sync that ends without a conflict.
        let (root, root_s) = lecture_library("auto-race-clean");
        let mut h = LectureHarness::new();
        h.repo_lock_timeout = Duration::from_secs(5);
        let ran = std::sync::atomic::AtomicBool::new(false);
        let worker = |_: &[&str], _: Duration| {
            ran.store(true, std::sync::atomic::Ordering::SeqCst);
            Ok(worker_ok("[]"))
        };
        let sync_lock = hold_repo_lock(&root, Duration::from_secs(1)).unwrap();

        let result = std::thread::scope(|scope| {
            let command = scope.spawn(|| h.run(false, &worker, |env| apply_auto_names_in(env, &root_s)));
            std::thread::sleep(Duration::from_millis(400));
            assert!(!ran.load(std::sync::atomic::Ordering::SeqCst), "it waits for the sync");
            drop(sync_lock);
            command.join().unwrap()
        });

        assert_eq!(result.unwrap(), AutoNamesResult::default());
        assert!(ran.load(std::sync::atomic::Ordering::SeqCst), "no conflict: the worker runs");
    }

    // A sync the scheduler began (Sync now, an owed sync at a job's end or at app start) holds the
    // library from `begin_manual_sync` on, but nothing holds the repo lock until its worker
    // reaches it. A command admitted in that window runs, commits, and the sync's conflict then
    // holds a library the command changed. So the library is held by a running sync as it is by a
    // conflict: the command is refused, with the same words, and changes nothing.

    /// After a command was refused for a sync that still runs: the hub still holds the library
    /// for the sync (no conflict), and the command registered nothing and left nothing waiting.
    fn assert_syncing_and_unregistered(h: &LectureHarness, root_s: &str) {
        assert!(h.hub.read(|s| s.is_held(root_s)), "the sync still holds the library");
        assert!(h.hub.read(|s| !s.is_conflicted(root_s)), "and it has not ended in a conflict");
        assert_eq!(h.hub.read(|s| s.running_in_library(root_s)), 0, "no command is registered");
        assert_eq!(h.hub.queued_tickets().len(), 0);
        assert!(h.launched().is_empty());
    }

    #[test]
    fn replace_lecture_is_refused_while_a_sync_runs_in_the_library() {
        let _id = IsolatedGitIdentityGuard::with_global_email();
        let (root, root_s) = lecture_library("replace-syncing");
        reading_state::write_reading_state_sync(&root_s, "Biology/digests/d.md".into(), 0.95).unwrap();
        rust_update(&root, "Biology/lecture.pdf", |f| f.replace_pending = true).unwrap();
        let h = LectureHarness::new();
        assert!(matches!(h.hub.begin_manual_sync(&root_s, &h.events), ManualSync::Begun));

        let err = h
            .run(false, &unreachable_worker, |env| replace_lecture_in(env, &root_s, "Biology", "digests/d.md"))
            .unwrap_err();

        assert_eq!(err, REPLACE_BUSY, "a running sync is as busy as a conflict, with the same words");
        assert_eq!(
            reading_entries(&root_s),
            vec!["Biology/digests/d.md".to_string()],
            "a refused Replace clears nothing and runs no worker"
        );
        assert_eq!(flags_of(&root, "Biology/lecture.pdf"), only(|f| f.replace_pending = true));
        assert_syncing_and_unregistered(&h, &root_s);
    }

    #[test]
    fn split_source_is_refused_while_a_sync_runs_in_the_library() {
        let (_root, root_s) = lecture_library("split-syncing");
        let h = LectureHarness::new();
        assert!(matches!(h.hub.begin_manual_sync(&root_s, &h.events), ManualSync::Begun));

        let err = h
            .run(false, &unreachable_worker, |env| split_source_in(env, &root_s, "Biology", "Biology/lecture.pdf"))
            .unwrap_err();

        assert_eq!(err, "A job is running in this library. Try again when it finishes.");
        assert_syncing_and_unregistered(&h, &root_s);
    }

    #[test]
    fn apply_auto_names_does_nothing_while_a_sync_runs_in_the_library() {
        let (_root, root_s) = lecture_library("auto-syncing");
        let h = LectureHarness::new();
        assert!(matches!(h.hub.begin_manual_sync(&root_s, &h.events), ManualSync::Begun));

        let result = h.run(false, &unreachable_worker, |env| apply_auto_names_in(env, &root_s)).unwrap();

        assert_eq!(result, AutoNamesResult::default(), "the same empty result as while a job runs");
        assert_syncing_and_unregistered(&h, &root_s);
    }

    #[test]
    fn a_lecture_command_runs_again_once_the_sync_that_refused_it_ended_clean() {
        let (_root, root_s) = lecture_library("auto-syncing-ended");
        let h = LectureHarness::new();
        let ran = std::sync::atomic::AtomicBool::new(false);
        let worker = |_: &[&str], _: Duration| {
            ran.store(true, std::sync::atomic::Ordering::SeqCst);
            Ok(worker_ok("[]"))
        };
        assert!(matches!(h.hub.begin_manual_sync(&root_s, &h.events), ManualSync::Begun));
        h.run(false, &worker, |env| apply_auto_names_in(env, &root_s)).unwrap();
        assert!(!ran.load(std::sync::atomic::Ordering::SeqCst), "held by the sync: no worker");

        h.hub.sync_done(&root_s, crate::job_scheduler::SyncOutcome::Ok, &h.events);
        h.run(false, &worker, |env| apply_auto_names_in(env, &root_s)).unwrap();

        assert!(ran.load(std::sync::atomic::Ordering::SeqCst), "the sync ended: the worker runs");
    }

    #[test]
    fn apply_auto_names_asked_at_job_finished_is_skipped_and_runs_once_the_jobs_sync_ended() {
        // The order the app ends a committing job in: `finish` (its owed sync begins) and only
        // then `arbor://job-finished`. A call made there is skipped, with the empty result a run
        // with nothing to name also returns; the call that works comes after the sync (the
        // library's `arbor://sync-state` idle with 0 running), as `apply_auto_names` documents.
        let (_root, root_s) = lecture_library("auto-job-finished");
        let h = LectureHarness::new();
        let ran = std::sync::atomic::AtomicBool::new(false);
        let worker = |_: &[&str], _: Duration| {
            ran.store(true, std::sync::atomic::Ordering::SeqCst);
            Ok(worker_ok(r#"[{"from":"Biology/lecture.pdf","to":"Biology/Cells.pdf"}]"#))
        };
        assert_eq!(h.submit_job("digest", &root_s, "Biology"), Admit::Started);
        h.hub.note_commit(&root_s);
        let next = h.hub.finish("digest", &h.events);
        assert_eq!(next.syncs.len(), 1, "the committing job's own sync begins at its end: {next:?}");

        let at_job_finished = h.run(false, &worker, |env| apply_auto_names_in(env, &root_s)).unwrap();
        assert_eq!(at_job_finished, AutoNamesResult::default());
        assert!(!ran.load(std::sync::atomic::Ordering::SeqCst), "skipped: the worker did not run");

        h.hub.sync_done(&root_s, crate::job_scheduler::SyncOutcome::Ok, &h.events);
        let after_the_sync = h.run(false, &worker, |env| apply_auto_names_in(env, &root_s)).unwrap();
        assert_eq!(
            after_the_sync.moves,
            vec![SourceMove { from: "Biology/lecture.pdf".into(), to: "Biology/Cells.pdf".into() }]
        );
        assert!(ran.load(std::sync::atomic::Ordering::SeqCst), "after the sync the worker runs");
    }

    #[test]
    fn apply_auto_names_returns_the_moves() {
        let (_root, root_s) = lecture_library("auto-moves");
        let h = LectureHarness::new();
        let calls = std::sync::Mutex::new(Vec::<Vec<String>>::new());
        let worker = |args: &[&str], _: Duration| {
            calls.lock().unwrap().push(args.iter().map(|a| a.to_string()).collect());
            Ok(worker_ok(r#"[{"from":"Biology/lecture-2.pdf","to":"Biology/Cells.pdf"}]"#))
        };
        let result = h.run(false, &worker, |env| apply_auto_names_in(env, &root_s)).unwrap();
        assert_eq!(
            result,
            AutoNamesResult {
                moves: vec![SourceMove { from: "Biology/lecture-2.pdf".into(), to: "Biology/Cells.pdf".into() }],
                failures: vec![],
            }
        );
        assert_eq!(
            *calls.lock().unwrap(),
            vec![vec!["apply-auto-names".to_string(), "--root".to_string(), root_s.clone()]]
        );
        let empty = |_: &[&str], _: Duration| Ok(worker_ok("[]"));
        assert_eq!(
            h.run(false, &empty, |env| apply_auto_names_in(env, &root_s)).unwrap(),
            AutoNamesResult::default()
        );
    }

    #[test]
    fn apply_auto_names_with_some_sources_failing_is_a_partial_success() {
        let (_root, root_s) = lecture_library("auto-partial");
        let h = LectureHarness::new();
        // Exit 1, the moves it made still on stdout, one line on stderr for each source it could not name.
        let worker = |_: &[&str], _: Duration| {
            Ok(WorkerOutput {
                stdout: "[{\"from\":\"Biology/a-2.pdf\",\"to\":\"Biology/Cells.pdf\"}]\n".into(),
                stderr: "Couldn't name Biology/b-2.pdf: the file is gone.\nCouldn't name Biology/c-2.pdf: the commit failed.\n"
                    .into(),
                code: Some(1),
            })
        };
        let result = h.run(false, &worker, |env| apply_auto_names_in(env, &root_s)).unwrap();
        assert_eq!(
            result,
            AutoNamesResult {
                moves: vec![SourceMove { from: "Biology/a-2.pdf".into(), to: "Biology/Cells.pdf".into() }],
                failures: vec![
                    "Couldn't name Biology/b-2.pdf: the file is gone.".into(),
                    "Couldn't name Biology/c-2.pdf: the commit failed.".into(),
                ],
            }
        );
        assert!(!h.busy(&root_s));
    }

    #[test]
    fn apply_auto_names_with_nothing_named_and_failures_is_an_error_with_their_lines() {
        let (_root, root_s) = lecture_library("auto-failed");
        let h = LectureHarness::new();
        let worker = |_: &[&str], _: Duration| {
            Ok(WorkerOutput {
                stdout: String::new(),
                stderr: "Couldn't name Biology/b-2.pdf: the file is gone.\nCouldn't name Biology/c-2.pdf: no title.\n"
                    .into(),
                code: Some(1),
            })
        };
        let err = h.run(false, &worker, |env| apply_auto_names_in(env, &root_s)).unwrap_err();
        assert_eq!(
            err,
            "Couldn't name Biology/b-2.pdf: the file is gone.\nCouldn't name Biology/c-2.pdf: no title."
        );
        assert!(!h.busy(&root_s));
    }

    // What a failing `apply-auto-names` writes to stderr is not only its failure lines: `uv run`
    // reports a rebuilt environment there, and a library's own tooling can add warnings. The
    // worker's failure lines are the ones that begin "Couldn't " (`lecture_rename.py`: "Couldn't
    // name <path> after its title: ..." and "Couldn't finish an earlier change to <path>: ...").
    const UV_CHATTER: &str = "Building arbor-worker @ file:///app/python\nBuilt arbor-worker @ file:///app/python\nUninstalled 1 package in 0.59ms\nInstalled 1 package in 1ms\n";

    #[test]
    fn apply_auto_names_partial_success_lists_only_the_workers_failure_lines() {
        let (_root, root_s) = lecture_library("auto-partial-chatter");
        let h = LectureHarness::new();
        let worker = |_: &[&str], _: Duration| {
            Ok(WorkerOutput {
                stdout: "[{\"from\":\"Biology/a-2.pdf\",\"to\":\"Biology/Cells.pdf\"}]\n".into(),
                stderr: format!(
                    "{UV_CHATTER}Couldn't name Biology/b-2.pdf after its title: the file is gone.\nCouldn't finish an earlier change to Biology/c.pdf: not UTF-8.\n"
                ),
                code: Some(1),
            })
        };

        let result = h.run(false, &worker, |env| apply_auto_names_in(env, &root_s)).unwrap();

        assert_eq!(
            result,
            AutoNamesResult {
                moves: vec![SourceMove { from: "Biology/a-2.pdf".into(), to: "Biology/Cells.pdf".into() }],
                failures: vec![
                    "Couldn't name Biology/b-2.pdf after its title: the file is gone.".into(),
                    "Couldn't finish an earlier change to Biology/c.pdf: not UTF-8.".into(),
                ],
            },
            "the build lines are not failed sources"
        );
    }

    #[test]
    fn apply_auto_names_with_nothing_named_reports_only_the_workers_failure_lines() {
        let (_root, root_s) = lecture_library("auto-failed-chatter");
        let h = LectureHarness::new();
        let worker = |_: &[&str], _: Duration| {
            Ok(WorkerOutput {
                stdout: String::new(),
                stderr: format!("{UV_CHATTER}Couldn't name Biology/b-2.pdf after its title: no title.\n"),
                code: Some(1),
            })
        };

        let err = h.run(false, &worker, |env| apply_auto_names_in(env, &root_s)).unwrap_err();

        assert_eq!(err, "Couldn't name Biology/b-2.pdf after its title: no title.");
    }

    #[test]
    fn apply_auto_names_refused_whole_says_the_workers_own_line_not_the_build_lines() {
        // A refusal of the whole command (the library can't be written) is one line that is not a
        // per-source failure; the build lines before it are no part of the message.
        let (_root, root_s) = lecture_library("auto-refused-chatter");
        let h = LectureHarness::new();
        let worker = |_: &[&str], _: Duration| {
            Ok(WorkerOutput {
                stdout: String::new(),
                stderr: format!("{UV_CHATTER}A sync is half done in this library. Finish it first.\n"),
                code: Some(1),
            })
        };

        let err = h.run(false, &worker, |env| apply_auto_names_in(env, &root_s)).unwrap_err();

        assert_eq!(err, "A sync is half done in this library. Finish it first.");
    }

    #[test]
    fn apply_auto_names_partial_success_without_a_recognised_failure_line_still_says_why() {
        // The worker ended in an error with some moves done, and none of its lines is a per-source
        // failure: the failure is not dropped, the worker's last line stands for it.
        let (_root, root_s) = lecture_library("auto-partial-unknown");
        let h = LectureHarness::new();
        let worker = |_: &[&str], _: Duration| {
            Ok(WorkerOutput {
                stdout: "[{\"from\":\"Biology/a-2.pdf\",\"to\":\"Biology/Cells.pdf\"}]\n".into(),
                stderr: format!("{UV_CHATTER}Something else went wrong.\n"),
                code: Some(1),
            })
        };

        let result = h.run(false, &worker, |env| apply_auto_names_in(env, &root_s)).unwrap();

        assert_eq!(result.moves.len(), 1);
        assert_eq!(result.failures, vec!["Something else went wrong.".to_string()]);
    }

    #[test]
    fn every_lecture_command_refuses_with_an_ssh_worker_and_changes_nothing() {
        let _id = IsolatedGitIdentityGuard::with_global_email();
        let (_root, root_s) = lecture_library("remote");
        reading_state::write_reading_state_sync(&root_s, "Biology/digests/d.md".into(), 0.95).unwrap();
        rust_update(Path::new(&root_s), "Biology/lecture.pdf", |f| f.replace_pending = true).unwrap();
        let flags_file = source_flags::flags_path(&root_s).unwrap();
        let flags_before = fs::read(&flags_file).unwrap();
        let h = LectureHarness::new();

        let replaced = h.run(true, &unreachable_worker, |env| {
            replace_lecture_in(env, &root_s, "Biology", "digests/d.md")
        });
        let split = h.run(true, &unreachable_worker, |env| {
            split_source_in(env, &root_s, "Biology", "Biology/lecture.pdf")
        });
        let kept = h.run(true, &unreachable_worker, |env| {
            keep_progress_in(env, &root_s, "Biology", "Biology/lecture.pdf")
        });
        let named = h.run(true, &unreachable_worker, |env| apply_auto_names_in(env, &root_s));

        assert_eq!(replaced.unwrap_err(), REMOTE_MESSAGE);
        assert_eq!(split.unwrap_err(), REMOTE_MESSAGE);
        assert_eq!(kept.unwrap_err(), REMOTE_MESSAGE);
        assert_eq!(named.unwrap_err(), REMOTE_MESSAGE);
        assert_eq!(reading_entries(&root_s), vec!["Biology/digests/d.md".to_string()]);
        assert_eq!(fs::read(&flags_file).unwrap(), flags_before, "keep_progress changed no flag");
        assert!(!h.busy(&root_s), "nothing was registered");
    }

    #[test]
    fn keep_progress_swaps_replace_pending_for_rebuild_and_keeps_the_other_flags() {
        let _id = IsolatedGitIdentityGuard::with_global_email();
        let (root, root_s) = lecture_library("keep-swap");
        rust_update(&root, "Biology/lecture.pdf", |f| {
            f.replace_pending = true;
            f.auto_name = true;
        })
        .unwrap();
        rust_update(&root, "Biology/other.pdf", |f| f.rebuild = true).unwrap();
        let h = LectureHarness::new();

        h.run(false, &unreachable_worker, |env| keep_progress_in(env, &root_s, "Biology", "Biology/lecture.pdf"))
            .unwrap();

        assert_eq!(
            flags_of(&root, "Biology/lecture.pdf"),
            source_flags::SourceFlags { auto_name: true, rebuild: true, replace_pending: false }
        );
        assert_eq!(flags_of(&root, "Biology/other.pdf"), only(|f| f.rebuild = true));
        // Run again, as a second click would: nothing changes.
        h.run(false, &unreachable_worker, |env| keep_progress_in(env, &root_s, "Biology", "Biology/lecture.pdf"))
            .unwrap();
        assert_eq!(
            flags_of(&root, "Biology/lecture.pdf"),
            source_flags::SourceFlags { auto_name: true, rebuild: true, replace_pending: false }
        );
    }

    #[test]
    fn keep_progress_leaves_a_source_that_is_not_replace_pending_alone() {
        let _id = IsolatedGitIdentityGuard::with_global_email();
        let (root, root_s) = lecture_library("keep-noop");
        let h = LectureHarness::new();
        h.run(false, &unreachable_worker, |env| keep_progress_in(env, &root_s, "Biology", "Biology/lecture.pdf"))
            .unwrap();
        assert_eq!(flags_of(&root, "Biology/lecture.pdf"), no_flags(), "no rebuild is invented");
        assert!(
            !source_flags::flags_path(&root_s).unwrap().exists(),
            "and no flags file is written for it"
        );
    }

    #[test]
    fn keep_progress_with_the_flags_lock_held_fails_and_changes_nothing() {
        let _id = IsolatedGitIdentityGuard::with_global_email();
        let (root, root_s) = lecture_library("keep-locked");
        rust_update(&root, "Biology/lecture.pdf", |f| f.replace_pending = true).unwrap();
        let path = source_flags::flags_path(&root_s).unwrap();
        let before = fs::read(&path).unwrap();
        let held = fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(path.with_file_name("source-flags.lock"))
            .unwrap();
        held.lock().unwrap();
        let h = LectureHarness::new();

        let started = Instant::now();
        let err = h
            .run(false, &unreachable_worker, |env| keep_progress_in(env, &root_s, "Biology", "Biology/lecture.pdf"))
            .unwrap_err();

        assert_eq!(err, FLAGS_FAILED);
        assert!(started.elapsed() >= Duration::from_millis(200), "it waited out the flags lock");
        assert_eq!(fs::read(&path).unwrap(), before, "the flags file is byte for byte as it was");
        assert_eq!(flags_of(&root, "Biology/lecture.pdf"), only(|f| f.replace_pending = true));
        drop(held);
        h.run(false, &unreachable_worker, |env| keep_progress_in(env, &root_s, "Biology", "Biology/lecture.pdf"))
            .unwrap();
        assert_eq!(flags_of(&root, "Biology/lecture.pdf"), only(|f| f.rebuild = true));
    }

    #[test]
    fn keep_progress_works_when_the_lectures_digest_file_is_gone() {
        let _id = IsolatedGitIdentityGuard::with_global_email();
        let (root, root_s) = lecture_library("keep-gone");
        fs::remove_file(root.join("Biology").join("digests").join("d.md")).unwrap();
        rust_update(&root, "Biology/lecture.pdf", |f| f.replace_pending = true).unwrap();
        let h = LectureHarness::new();
        h.run(false, &unreachable_worker, |env| keep_progress_in(env, &root_s, "Biology", "Biology/lecture.pdf"))
            .unwrap();
        assert_eq!(flags_of(&root, "Biology/lecture.pdf"), only(|f| f.rebuild = true));
    }

    #[test]
    fn keep_progress_takes_the_repo_lock_before_the_flags_lock_and_never_writes_the_moves_journal() {
        let _id = IsolatedGitIdentityGuard::with_global_email();
        let (root, root_s) = lecture_library("keep-lock-order");
        rust_update(&root, "Biology/lecture.pdf", |f| f.replace_pending = true).unwrap();
        let path = source_flags::flags_path(&root_s).unwrap();
        let journal = path.with_file_name("source-moves.json");
        let journal_bytes = br#"{"moves":[{"from":"Biology/a.pdf","to":"Biology/b.pdf"}]}"#;
        fs::write(&journal, journal_bytes).unwrap();
        let before = fs::read(&path).unwrap();
        let mut h = LectureHarness::new();
        h.repo_lock_timeout = Duration::from_millis(200);

        // A worker move holds the repo lock for its whole run: keep_progress waits for it, and
        // gives up without touching the flags when it stays held.
        let moving = hold_repo_lock(Path::new(&root_s), Duration::from_secs(1)).unwrap();
        let err = h
            .run(false, &unreachable_worker, |env| keep_progress_in(env, &root_s, "Biology", "Biology/lecture.pdf"))
            .unwrap_err();
        assert_eq!(err, "The library is busy. Try again in a moment.");
        assert_eq!(fs::read(&path).unwrap(), before);
        drop(moving);

        h.run(false, &unreachable_worker, |env| keep_progress_in(env, &root_s, "Biology", "Biology/lecture.pdf"))
            .unwrap();
        assert_eq!(flags_of(&root, "Biology/lecture.pdf"), only(|f| f.rebuild = true));
        assert_eq!(fs::read(&journal).unwrap(), journal_bytes, "the journal is the worker's alone");
        let beside: Vec<String> = fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert!(
            beside.iter().all(|n| n == "source-flags.json" || n == "source-flags.lock" || n == "source-moves.json"),
            "no temp file is left beside the flags: {beside:?}"
        );
    }

    #[test]
    fn a_worker_failure_is_the_one_stderr_line_of_a_refusal_and_names_the_exit_otherwise() {
        let out = |stderr: &str, code: Option<i32>| WorkerOutput {
            stdout: String::new(),
            stderr: stderr.into(),
            code,
        };
        assert_eq!(worker_failure_message(&out("Invalid path\n", Some(1))), "Invalid path");
        assert_eq!(
            worker_failure_message(&out("warning: noise\nInvalid path\n", Some(1))),
            "Invalid path",
            "the refusal is the last line"
        );
        assert_eq!(
            worker_failure_message(&out("Traceback\nValueError: x\n", Some(2))),
            "worker failed (exit 2): ValueError: x"
        );
        assert_eq!(worker_failure_message(&out("", Some(1))), "worker failed (exit 1)");
        assert_eq!(worker_failure_message(&out("killed\n", None)), "worker was stopped: killed");
        // A worker that exits 0 with no JSON is an error too, not an empty result.
        assert!(lecture_command_json(&worker_ok("")).is_err());
        let moves = out("", Some(0));
        assert!(auto_names_result(&moves).is_err());
    }

    #[cfg(unix)]
    fn fake_script(label: &str, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_root(label);
        let path = dir.join("fake-worker.sh");
        fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    #[cfg(unix)]
    #[test]
    fn run_worker_capture_keeps_stdout_stderr_and_the_exit_code_of_a_failing_worker() {
        let _guard = crate::worker::WORKER_ENV_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let script = fake_script(
            "capture",
            "echo '[{\"from\":\"a\",\"to\":\"b\"}]'\necho \"line one\" >&2\necho \"Couldn't name a2: line two\" >&2\nexit 1",
        );
        unsafe {
            std::env::set_var("ARBOR_WORKER_CMD", script.to_string_lossy().as_ref());
            std::env::set_var("ARBOR_WORKER_NO_SIDECAR", "1");
        }
        let out = run_worker_capture(Path::new("/tmp"), &["apply-auto-names"], &[], Duration::from_secs(10));
        unsafe {
            std::env::remove_var("ARBOR_WORKER_CMD");
            std::env::remove_var("ARBOR_WORKER_NO_SIDECAR");
        }
        let out = out.unwrap();
        assert_eq!(out.code, Some(1));
        assert_eq!(out.stdout.trim(), r#"[{"from":"a","to":"b"}]"#);
        assert_eq!(out.stderr, "line one\nCouldn't name a2: line two\n");
        let partial = auto_names_result(&out).unwrap();
        assert_eq!(partial.moves, vec![SourceMove { from: "a".into(), to: "b".into() }]);
        assert_eq!(partial.failures, vec!["Couldn't name a2: line two".to_string()], "the other line is not a failure");
    }

    #[cfg(unix)]
    #[test]
    fn run_worker_capture_stops_a_worker_that_outlives_its_deadline() {
        let _guard = crate::worker::WORKER_ENV_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let script = fake_script("capture-slow", "sleep 30 &\nwait");
        unsafe {
            std::env::set_var("ARBOR_WORKER_CMD", script.to_string_lossy().as_ref());
            std::env::set_var("ARBOR_WORKER_NO_SIDECAR", "1");
        }
        let started = Instant::now();
        let err = run_worker_capture(Path::new("/tmp"), &["probe"], &[], Duration::from_secs(1)).unwrap_err();
        unsafe {
            std::env::remove_var("ARBOR_WORKER_CMD");
            std::env::remove_var("ARBOR_WORKER_NO_SIDECAR");
        }
        assert_eq!(err, "worker timed out after 1s: probe");
        assert!(started.elapsed() < Duration::from_secs(5), "its grandchild did not hold the call");
    }

    /// Whether process `pid` is gone (or a zombie nobody has reaped yet, which runs nothing).
    #[cfg(unix)]
    fn process_is_gone(pid: &str) -> bool {
        let out = Command::new("ps").args(["-o", "stat=", "-p", pid]).output().unwrap();
        let stat = String::from_utf8_lossy(&out.stdout);
        stat.trim().is_empty() || stat.trim().starts_with('Z')
    }

    /// A worker that prints its answer and exits at once, but leaves a background child that
    /// inherited its stdout and stderr (an ssh ControlPersist master or a credential helper does
    /// this): the pipes stay open after the worker is gone. Returns the child's pid file.
    #[cfg(unix)]
    fn worker_that_leaves_a_pipe_holder(label: &str, answer: &str) -> (PathBuf, PathBuf) {
        let pid_file = temp_root(&format!("{label}-pid")).join("holder.pid");
        let script = fake_script(
            label,
            &format!("sleep 8 &\necho $! > '{}'\necho '{answer}'\nexit 0", pid_file.display()),
        );
        (script, pid_file)
    }

    /// Stop the pipe holder a fake worker left (the pid it wrote), which this test's worker started.
    #[cfg(unix)]
    fn stop_pipe_holder(pid_file: &Path) {
        if let Ok(text) = fs::read_to_string(pid_file) {
            if let Ok(pid) = text.trim().parse::<libc::pid_t>() {
                unsafe { libc::kill(pid, libc::SIGKILL) };
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn run_worker_capture_returns_a_moment_after_the_worker_exits_not_at_its_deadline_when_a_grandchild_holds_the_pipes() {
        let _guard = crate::worker::WORKER_ENV_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let (script, pid_file) = worker_that_leaves_a_pipe_holder("capture-holder", "[]");
        unsafe {
            std::env::set_var("ARBOR_WORKER_CMD", script.to_string_lossy().as_ref());
            std::env::set_var("ARBOR_WORKER_NO_SIDECAR", "1");
        }
        let started = Instant::now();
        // The real deadline of Replace and New lecture: two minutes.
        let out = run_worker_capture(Path::new("/tmp"), &["probe"], &[], REPLACE_LECTURE_DEADLINE);
        let took = started.elapsed();
        unsafe {
            std::env::remove_var("ARBOR_WORKER_CMD");
            std::env::remove_var("ARBOR_WORKER_NO_SIDECAR");
        }
        let holder_gone = process_is_gone(fs::read_to_string(&pid_file).unwrap().trim());
        stop_pipe_holder(&pid_file);

        assert!(took < Duration::from_secs(2), "the worker was gone at once and the call took {took:?}");
        let out = out.unwrap();
        assert_eq!(out.code, Some(0), "the worker itself ended well");
        assert_eq!(out.stdout.trim(), "[]", "what it printed is kept");
        assert!(!holder_gone, "setup: the holder still ran when the call returned, so it still held the pipes");
    }

    #[cfg(unix)]
    #[test]
    fn run_worker_capture_returns_at_once_when_a_clean_worker_leaves_no_pipe_holder() {
        // The control: a worker that exits cleanly with no pipe holder returns at once, not at its deadline.
        let _guard = crate::worker::WORKER_ENV_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let script = fake_script("capture-clean", "echo '[]'\necho warn >&2\nexit 0");
        unsafe {
            std::env::set_var("ARBOR_WORKER_CMD", script.to_string_lossy().as_ref());
            std::env::set_var("ARBOR_WORKER_NO_SIDECAR", "1");
        }
        let started = Instant::now();
        let out = run_worker_capture(Path::new("/tmp"), &["probe"], &[], Duration::from_secs(30)).unwrap();
        let took = started.elapsed();
        unsafe {
            std::env::remove_var("ARBOR_WORKER_CMD");
            std::env::remove_var("ARBOR_WORKER_NO_SIDECAR");
        }
        assert!(took < Duration::from_secs(5), "returned after {took:?}, not at its deadline");
        assert_eq!((out.stdout.trim(), out.stderr.trim(), out.code), ("[]", "warn", Some(0)));
    }

    #[cfg(unix)]
    #[test]
    fn split_source_frees_the_library_soon_after_a_worker_that_left_a_pipe_holder() {
        let _guard = crate::worker::WORKER_ENV_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let (script, pid_file) = worker_that_leaves_a_pipe_holder(
            "split-holder",
            r#"{"from":"Biology/a.pdf","to":"Biology/a-2.pdf"}"#,
        );
        unsafe {
            std::env::set_var("ARBOR_WORKER_CMD", script.to_string_lossy().as_ref());
            std::env::set_var("ARBOR_WORKER_NO_SIDECAR", "1");
        }
        let (_root, root_s) = lecture_library("split-holder");
        let h = LectureHarness::new();
        // The command's own deadline (`SPLIT_SOURCE_DEADLINE`, two minutes) goes to the capture.
        let worker = |args: &[&str], deadline: Duration| run_worker_capture(Path::new("/tmp"), args, &[], deadline);
        let started = Instant::now();

        let result = h.run(false, &worker, |env| split_source_in(env, &root_s, "Biology", "Biology/a.pdf"));
        let took = started.elapsed();
        let digest = h.submit_job("digest", &root_s, "Biology");
        unsafe {
            std::env::remove_var("ARBOR_WORKER_CMD");
            std::env::remove_var("ARBOR_WORKER_NO_SIDECAR");
        }
        stop_pipe_holder(&pid_file);

        assert_eq!(result.unwrap(), SourceMove { from: "Biology/a.pdf".into(), to: "Biology/a-2.pdf".into() });
        assert!(took < Duration::from_secs(2), "the command held the library for {took:?}");
        assert_eq!(h.hub.read(|s| s.commands_running()), 0, "and no command is registered");
        assert_eq!(digest, Admit::Started, "a digest job submitted after the worker exited starts at once");
    }

    /// C136, C138: the worker, which leads its own process group, has exited and been reaped
    /// while a process that left the group (`setsid`, as an ssh ControlPersist master does) still
    /// holds its pipes. Once the leader's pid is free, an unrelated process group takes the
    /// number. Nothing `run_worker_capture` does afterwards may signal that group.
    ///
    /// Handing a pid to someone else needs a pid namespace (`ns_last_pid`), so this runs only
    /// inside `unshare -Urpf --mount-proc`; the test below starts it there. By hand:
    /// `unshare -Urpf --mount-proc <test binary> pid_reuse_victim --include-ignored --nocapture --test-threads=1`
    #[cfg(target_os = "linux")]
    #[test]
    #[ignore]
    fn pid_reuse_victim_of_the_capture_after_its_worker_exited() {
        let _guard = crate::worker::WORKER_ENV_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let pids = temp_root("pid-reuse-pids");
        let (leader_file, holder_file) = (pids.join("leader.pid"), pids.join("holder.pid"));
        let script = fake_script(
            "pid-reuse",
            &format!(
                "echo $$ > '{}'\nsetsid sleep 8 &\necho $! > '{}'\necho '[]'\nexit 0",
                leader_file.display(),
                holder_file.display()
            ),
        );
        unsafe {
            std::env::set_var("ARBOR_WORKER_CMD", script.to_string_lossy().as_ref());
            std::env::set_var("ARBOR_WORKER_NO_SIDECAR", "1");
        }
        // A short deadline: a capture that still signals at its deadline does it inside this test.
        let capture = std::thread::spawn(|| {
            run_worker_capture(Path::new("/tmp"), &["probe"], &[], Duration::from_secs(3))
        });
        let leader: libc::pid_t = loop {
            if let Some(pid) = fs::read_to_string(&leader_file).ok().and_then(|t| t.trim().parse().ok()) {
                break pid;
            }
            std::thread::sleep(Duration::from_millis(5));
        };
        // Gone from /proc: exited and reaped, so the number is free.
        while Path::new(&format!("/proc/{leader}")).exists() {
            std::thread::sleep(Duration::from_millis(2));
        }
        // The next pid handed out is the leader's old one, and it leads a group of its own.
        fs::write("/proc/sys/kernel/ns_last_pid", format!("{}", leader - 1)).unwrap();
        let mut victim = {
            use std::os::unix::process::CommandExt;
            Command::new("sleep").arg("30").process_group(0).spawn().unwrap()
        };
        let victim_pid = victim.id() as libc::pid_t;
        let out = capture.join().unwrap();
        // Past the capture's reader grace and well inside its deadline: a late signal lands here.
        std::thread::sleep(Duration::from_millis(400));
        let victim_status = victim.try_wait().unwrap();
        unsafe {
            std::env::remove_var("ARBOR_WORKER_CMD");
            std::env::remove_var("ARBOR_WORKER_NO_SIDECAR");
        }
        stop_pipe_holder(&holder_file);
        if victim_status.is_none() {
            let _ = victim.kill();
            let _ = victim.wait();
        }

        assert_eq!(victim_pid, leader, "setup: the victim did not get the leader's old pid");
        assert_eq!(out.unwrap().stdout.trim(), "[]", "the capture still returned the worker's answer");
        assert_eq!(victim_status, None, "run_worker_capture signalled a group that is not its worker's");
    }

    /// Runs the test above in a pid namespace of its own. Skipped (and says so) where `unshare`
    /// or unprivileged user namespaces are not available.
    #[cfg(target_os = "linux")]
    #[test]
    fn run_worker_capture_never_signals_a_group_that_took_the_exited_workers_pid() {
        let unshare = |args: &[&str]| {
            Command::new("unshare").args(["-Urpf", "--mount-proc"]).args(args).output()
        };
        match unshare(&["true"]) {
            Ok(out) if out.status.success() => {}
            other => {
                eprintln!("skipped: cannot start a user and pid namespace here ({other:?})");
                return;
            }
        }
        let exe = std::env::current_exe().unwrap();
        let exe = exe.to_str().unwrap();
        let out = unshare(&[
            exe,
            "pid_reuse_victim",
            "--include-ignored",
            "--nocapture",
            "--test-threads=1",
        ])
        .unwrap();
        assert!(
            out.status.success(),
            "in the namespace:\n{}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    // ---- the real Python worker behind the lecture commands -------------------------------------
    //
    // They need `uv`, `git` and the worker's Python environment, so they run only on request:
    // `cargo test --manifest-path desktop/src-tauri/Cargo.toml real_worker -- --ignored --nocapture`

    #[cfg(unix)]
    fn git_in(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git").arg("-C").arg(dir).args(args).output().unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    /// A committed library with class `Bio`, whose lecture `digests/2026-08-12.md` ("Cell
    /// Respiration") came from `Bio/lec.pdf`, in the shape the worker's own Update leaves.
    #[cfg(unix)]
    fn committed_lecture_library(label: &str) -> (PathBuf, String) {
        let root = temp_root(label);
        let root_s = root.to_str().unwrap().to_string();
        git_in(&root, &["init", "-q"]);
        git_in(&root, &["config", "user.email", "test@arbor.local"]);
        git_in(&root, &["config", "user.name", "Arbor Test"]);
        let course = root.join("Bio");
        fs::create_dir_all(course.join("digests")).unwrap();
        fs::write(root.join(".gitignore"), "_arbor_cache/\n.arbor/arbor.db*\n").unwrap();
        fs::write(course.join("lec.pdf"), b"%PDF-1.4 a source").unwrap();
        fs::write(
            course.join("digests").join("2026-08-12.md"),
            "<!-- arbor-pages:1-2 -->\n# Cell Respiration\n\n## Overview\nNotes.\n",
        )
        .unwrap();
        write_course_manifest(
            &root,
            "Bio",
            serde_json::json!({
                "version": 2,
                "records": [{
                    "source_path": "Bio/lec.pdf", "source_hash": "h", "page_count": 2,
                    "start_page": 1, "end_page": 2, "digest_file": "digests/2026-08-12.md",
                    "model_id": "m", "processing_path": "pdf_images", "generate_mode": "single",
                    "chunk_count": null, "digested_at": "2026-08-12T00:00:00+00:00",
                }],
                "sources": {},
            }),
        );
        git_in(&root, &["add", "."]);
        git_in(&root, &["commit", "-q", "-m", "digest"]);
        (root, root_s)
    }

    /// Run `f` with `ARBOR_WORKER_CMD` set to the real worker, its memory capped as every
    /// Python run of this project is.
    #[cfg(unix)]
    fn with_real_worker<T>(f: impl FnOnce(FakeWorker) -> T) -> T {
        use std::os::unix::fs::PermissionsExt;
        let _guard = crate::worker::WORKER_ENV_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let app_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join("..").canonicalize().unwrap();
        let wrapper = temp_root("real-worker").join("worker.sh");
        fs::write(
            &wrapper,
            format!(
                "#!/bin/sh\nulimit -v 4000000\nexec uv run --project {} arbor-worker \"$@\"\n",
                app_dir.join("python").display()
            ),
        )
        .unwrap();
        fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();
        unsafe {
            std::env::set_var("ARBOR_WORKER_CMD", wrapper.to_string_lossy().as_ref());
            std::env::set_var("ARBOR_WORKER_NO_SIDECAR", "1");
        }
        let run = move |args: &[&str], deadline: Duration| run_worker_capture(&app_dir, args, &[], deadline);
        let result = f(&run);
        unsafe {
            std::env::remove_var("ARBOR_WORKER_CMD");
            std::env::remove_var("ARBOR_WORKER_NO_SIDECAR");
        }
        result
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "needs uv, git and the Python worker; run with --ignored"]
    fn real_worker_split_source_moves_the_file() {
        let (root, root_s) = committed_lecture_library("real-split");
        let h = LectureHarness::new();

        let moved = with_real_worker(|worker| {
            h.run(false, worker, |env| split_source_in(env, &root_s, "Bio", "Bio/lec.pdf"))
        })
        .unwrap();

        assert_eq!(moved, SourceMove { from: "Bio/lec.pdf".into(), to: "Bio/lec-2.pdf".into() });
        assert!(!root.join("Bio/lec.pdf").exists());
        assert_eq!(fs::read(root.join("Bio/lec-2.pdf")).unwrap(), b"%PDF-1.4 a source");
        assert_eq!(flags_of(&root, "Bio/lec-2.pdf"), only(|f| f.auto_name = true));
        assert_eq!(git_in(&root, &["log", "-1", "--format=%s"]), "lecture: keep Bio/lec-2.pdf as a new file");
        assert_eq!(git_in(&root, &["status", "--porcelain"]), "", "the move is committed");
        assert!(!h.busy(&root_s));
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "needs uv, git and the Python worker; run with --ignored"]
    fn real_worker_replace_lecture_clears_the_reading_state_and_flags_the_source_for_a_rebuild() {
        let _id = IsolatedGitIdentityGuard::with_global_email();
        let (root, root_s) = committed_lecture_library("real-replace");
        // The repo's own identity decides the user directory, as it does for the worker.
        reading_state::write_reading_state_sync(&root_s, "Bio/digests/2026-08-12.md".into(), 0.95).unwrap();
        rust_update(&root, "Bio/lec.pdf", |f| f.replace_pending = true).unwrap();
        let h = LectureHarness::new();

        let replaced = with_real_worker(|worker| {
            h.run(false, worker, |env| replace_lecture_in(env, &root_s, "Bio", "Bio/digests/2026-08-12.md"))
        })
        .unwrap();

        assert_eq!(
            replaced,
            ReplaceLectureResult {
                digest_file: "digests/2026-08-12.md".into(),
                removed: ReplaceRemoved { cards: 0, questions: 0, nodes: 0, progress: 0 },
            }
        );
        assert_eq!(reading_entries(&root_s), Vec::<String>::new(), "the lecture reads as unread");
        assert_eq!(
            flags_of(&root, "Bio/lec.pdf"),
            only(|f| f.rebuild = true),
            "replace_pending became rebuild"
        );
        assert!(!h.busy(&root_s));

        // A source whose file is gone is refused with the worker's line, and the library is free.
        fs::remove_file(root.join("Bio/lec.pdf")).unwrap();
        let refused = with_real_worker(|worker| {
            h.run(false, worker, |env| replace_lecture_in(env, &root_s, "Bio", "digests/2026-08-12.md"))
        })
        .unwrap_err();
        assert!(!refused.is_empty() && !refused.contains("worker failed"), "{refused}");
        assert!(!h.busy(&root_s));
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "needs uv, git and the Python worker; run with --ignored"]
    fn real_worker_apply_auto_names_renames_a_flagged_source_after_its_title() {
        let (root, root_s) = committed_lecture_library("real-auto-names");
        rust_update(&root, "Bio/lec.pdf", |f| f.auto_name = true).unwrap();
        let h = LectureHarness::new();

        let named =
            with_real_worker(|worker| h.run(false, worker, |env| apply_auto_names_in(env, &root_s))).unwrap();

        assert_eq!(
            named,
            AutoNamesResult {
                moves: vec![SourceMove { from: "Bio/lec.pdf".into(), to: "Bio/Cell Respiration.pdf".into() }],
                failures: vec![],
            }
        );
        assert!(root.join("Bio/Cell Respiration.pdf").is_file() && !root.join("Bio/lec.pdf").exists());
        assert_eq!(flags_of(&root, "Bio/Cell Respiration.pdf"), no_flags(), "the flag is cleared");
        assert_eq!(git_in(&root, &["status", "--porcelain", "-uall"]), "");

        // While a job runs the same call renames nothing and says so.
        rust_update(&root, "Bio/Cell Respiration.pdf", |f| f.auto_name = true).unwrap();
        assert_eq!(h.submit_job("running", &root_s, "Bio"), Admit::Started);
        let idle = with_real_worker(|worker| h.run(false, worker, |env| apply_auto_names_in(env, &root_s))).unwrap();
        assert_eq!(idle, AutoNamesResult::default());
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "needs uv, git and the Python worker; run with --ignored"]
    fn real_worker_apply_auto_names_partial_run_reports_only_the_failed_source() {
        // Class `Bio` can be named; class `Chem` is flagged and its manifest is unreadable.
        let (root, root_s) = committed_lecture_library("real-auto-partial");
        fs::create_dir_all(root.join("Chem")).unwrap();
        fs::write(root.join("Chem/x.pdf"), b"%PDF-1.4 x").unwrap();
        fs::write(root.join("Chem/arbor-course.json"), b"not json").unwrap();
        git_in(&root, &["add", "."]);
        git_in(&root, &["commit", "-q", "-m", "chem"]);
        rust_update(&root, "Bio/lec.pdf", |f| f.auto_name = true).unwrap();
        rust_update(&root, "Chem/x.pdf", |f| f.auto_name = true).unwrap();
        let h = LectureHarness::new();

        let result =
            with_real_worker(|worker| h.run(false, worker, |env| apply_auto_names_in(env, &root_s))).unwrap();

        assert_eq!(
            result.moves,
            vec![SourceMove { from: "Bio/lec.pdf".into(), to: "Bio/Cell Respiration.pdf".into() }]
        );
        assert_eq!(result.failures.len(), 1, "one failed source, one line: {:?}", result.failures);
        assert!(
            result.failures[0].starts_with("Couldn't name Chem/x.pdf after its title:"),
            "{:?}",
            result.failures
        );
        assert_eq!(flags_of(&root, "Chem/x.pdf"), only(|f| f.auto_name = true), "the failed source keeps its flag");
        assert!(!h.busy(&root_s));
    }

    // ---- a lecture command against a sync the app began (council P10 round 1) ------------------

    /// `root` has a remote the sync pulls from and a peer that edited `Bio/course.md`, and this
    /// copy edited the same line without pushing: the next sync ends in a conflict. The remote
    /// takes a second to answer a fetch, as a real one does, so the sync is still running when a
    /// command is tried beside it.
    #[cfg(unix)]
    fn set_up_conflicting_remote(root: &Path) {
        let base = root.parent().unwrap().join(format!("{}-remote", root.file_name().unwrap().to_string_lossy()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        let (remote, peer) = (base.join("remote.git"), base.join("peer"));
        git_in(&base, &["init", "--bare", "-q", "-b", "main", remote.to_str().unwrap()]);
        git_in(root, &["branch", "-M", "main"]);
        fs::write(root.join("Bio/course.md"), "# Bio v1\n").unwrap();
        git_in(root, &["add", "-A"]);
        git_in(root, &["commit", "-q", "-m", "course"]);
        git_in(root, &["remote", "add", "origin", remote.to_str().unwrap()]);
        git_in(root, &["push", "-q", "-u", "origin", "main"]);
        git_in(root, &["remote", "add", "arbor", remote.to_str().unwrap()]);
        git_in(&base, &["clone", "-q", remote.to_str().unwrap(), peer.to_str().unwrap()]);
        git_in(&peer, &["config", "user.name", "Peer"]);
        git_in(&peer, &["config", "user.email", "peer@x.invalid"]);
        fs::write(peer.join("Bio/course.md"), "# Bio v2 from peer\n").unwrap();
        git_in(&peer, &["commit", "-qam", "peer edit"]);
        git_in(&peer, &["push", "-q", "origin", "main"]);
        fs::write(root.join("Bio/course.md"), "# Bio v2 from me\n").unwrap();
        git_in(root, &["commit", "-qam", "my edit"]);
        let slow = base.join("slow-upload-pack.sh");
        fs::write(&slow, "#!/bin/sh\nsleep 1\nexec git-upload-pack \"$@\"\n").unwrap();
        let chmod = Command::new("chmod").args(["+x", slow.to_str().unwrap()]).status().unwrap();
        assert!(chmod.success());
        git_in(root, &["config", "remote.origin.uploadpack", slow.to_str().unwrap()]);
    }

    /// The app's order: Sync now (or an owed sync at a job's end, or at app start) holds the
    /// library for the sync and spawns its worker on a thread; nothing holds git.lock until that
    /// worker's `repo_lock`. A lecture command the user starts meanwhile must be refused, not
    /// admitted: it would find the lock free, see no conflict yet and run, and the sync, taking
    /// the lock first, ends in a conflict. Returns what the command answered, and how the sync
    /// ended (exit code, whether a conflict session was written, the newest commit's subject).
    #[cfg(unix)]
    fn command_beside_a_real_sync_that_conflicts<T: Send>(
        root: &Path,
        h: &LectureHarness,
        command: impl FnOnce(FakeWorker) -> T + Send,
    ) -> (T, Option<i32>, bool, String) {
        let root_s = root.to_str().unwrap().to_string();
        let app_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join("..").canonicalize().unwrap();
        let (result, sync) = with_real_worker(|worker| {
            assert!(matches!(h.hub.begin_manual_sync(&root_s, &h.events), ManualSync::Begun));
            let sync = std::thread::spawn({
                let (root_s, app_dir) = (root_s.clone(), app_dir.clone());
                move || run_worker_capture(&app_dir, &["sync", "--root", &root_s], &[], Duration::from_secs(60))
            });
            // The sync's worker is still starting: it holds no repo lock yet.
            std::thread::sleep(Duration::from_millis(30));
            let result = command(worker);
            (result, sync.join().unwrap().unwrap())
        });
        let session = root.join(".arbor/sync-conflict.json").is_file();
        let newest = git_in(root, &["log", "-1", "--format=%s"]);
        (result, sync.code, session, newest)
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "needs uv, git and the Python worker; run with --ignored"]
    fn real_worker_replace_is_refused_beside_a_sync_that_ends_in_a_conflict() {
        let _id = IsolatedGitIdentityGuard::with_global_email();
        let (root, root_s) = committed_lecture_library("real-race-replace");
        set_up_conflicting_remote(&root);
        rust_update(&root, "Bio/lec.pdf", |f| f.replace_pending = true).unwrap();
        reading_state::write_reading_state_sync(&root_s, "Bio/digests/2026-08-12.md".into(), 0.95).unwrap();
        let h = LectureHarness::new();

        let (result, sync_exit, session, newest) = command_beside_a_real_sync_that_conflicts(&root, &h, |worker| {
            h.run(false, worker, |env| replace_lecture_in(env, &root_s, "Bio", "Bio/digests/2026-08-12.md"))
        });

        assert_eq!(result.unwrap_err(), REPLACE_BUSY, "the sync holds the library: Replace is refused");
        assert_eq!(sync_exit, Some(2), "the sync still ended in its conflict");
        assert!(session, "and its session is the library's hold");
        assert!(!newest.starts_with("lecture:"), "nothing was committed beside the sync: {newest}");
        assert_eq!(
            reading_entries(&root_s),
            vec!["Bio/digests/2026-08-12.md".to_string()],
            "the lecture is still read"
        );
        assert_eq!(flags_of(&root, "Bio/lec.pdf"), only(|f| f.replace_pending = true), "the flag is untouched");
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "needs uv, git and the Python worker; run with --ignored"]
    fn real_worker_apply_auto_names_does_nothing_beside_a_sync_that_ends_in_a_conflict() {
        let _id = IsolatedGitIdentityGuard::with_global_email();
        let (root, root_s) = committed_lecture_library("real-race-auto");
        set_up_conflicting_remote(&root);
        rust_update(&root, "Bio/lec.pdf", |f| f.auto_name = true).unwrap();
        let h = LectureHarness::new();

        let (result, sync_exit, session, newest) = command_beside_a_real_sync_that_conflicts(&root, &h, |worker| {
            h.run(false, worker, |env| apply_auto_names_in(env, &root_s))
        });

        assert_eq!(result.unwrap(), AutoNamesResult::default(), "the sync holds the library: nothing is named");
        assert_eq!(sync_exit, Some(2), "the sync still ended in its conflict");
        assert!(session, "and its session is the library's hold");
        assert!(!newest.starts_with("lecture:"), "nothing was committed beside the sync: {newest}");
        assert!(root.join("Bio/lec.pdf").is_file(), "the source keeps its name");
        assert_eq!(flags_of(&root, "Bio/lec.pdf"), only(|f| f.auto_name = true), "and its flag");
    }
}

#[tauri::command]
pub async fn search_knowledge(
    root: String,
    query: String,
    limit: Option<u32>,
) -> Result<Vec<SearchHit>, String> {
    spawn_blocking_cmd(move || {
        search::search_documents(Path::new(&root), &query, limit.unwrap_or(25))
    })
    .await
}

#[tauri::command]
pub async fn reindex_knowledge(app: tauri::AppHandle, root: String) -> Result<serde_json::Value, String> {
    spawn_blocking_cmd(move || {
        run_worker_json_app(&app, &["reindex", "--root", &root])
    })
    .await
}

#[tauri::command]
pub async fn start_folder_watch(app: tauri::AppHandle, root: String) -> Result<(), String> {
    spawn_blocking_cmd_unit(move || {
        let watch = app.state::<Arc<WatchState>>();
        watch.start(app.clone(), PathBuf::from(root));
        Ok(())
    })
    .await
}

#[tauri::command]
pub async fn init_arbor_db(root: String) -> Result<(), String> {
    spawn_blocking_cmd_unit(move || {
        jobs::ensure_db(Path::new(&root))?;
        db::remove_stale_vector_index(Path::new(&root));
        Ok(())
    })
    .await
}

#[tauri::command]
pub async fn list_jobs(
    app: tauri::AppHandle,
    root: String,
    limit: Option<u32>,
) -> Result<Vec<jobs::JobSummary>, String> {
    spawn_blocking_cmd(move || {
        // Rows still `running` or `queued` from an app that closed are ended here, under the
        // scheduler lock so a job being started cannot be mistaken for one of them. The first
        // look at a library also clears a jobs-running marker a crash left behind.
        let hub = app.state::<JobHub>();
        hub.refresh_conflict_hold(&root, &app);
        if let Err(error) = hub.reconcile_library(Path::new(&root)) {
            eprintln!("could not end stale jobs: {error}");
        }
        jobs::list_jobs(Path::new(&root), limit.unwrap_or(20))
    })
    .await
}

#[tauri::command]
pub async fn get_job_events(root: String, job_id: String) -> Result<Vec<jobs::JobEventRow>, String> {
    spawn_blocking_cmd(move || {
        jobs::job_events(Path::new(&root), &job_id)
    })
    .await
}

/// An Update with no files only rebuilds class notebooks a cancel left unbuilt. A remote
/// worker syncs the classes named by the selected files, so it has nothing to sync and
/// could not bring a rebuilt notebook back: that case runs on this computer only.
fn remote_update_needs_files(remote: bool, selections: usize) -> Result<(), String> {
    if remote && selections == 0 {
        return Err("A class notebook left unbuilt by a cancelled Update is rebuilt on this computer. \
Set this library's worker to This computer in Settings → Workers, or add a file to process."
            .to_string());
    }
    Ok(())
}

/// One class of an Update and the files picked in it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClassSelection {
    pub course: String,
    pub selections: Vec<Selection>,
}

/// Split the picked files by class (the first path component), keeping the order the
/// classes first appear in. A path with no class is an error.
pub fn split_selections_by_class(selections: &[Selection]) -> Result<Vec<ClassSelection>, String> {
    let paths: Vec<&str> = selections.iter().map(|s| s.path.as_str()).collect();
    let courses = crate::remote_job::courses_from_selection_paths(&paths)?;
    Ok(courses
        .into_iter()
        .map(|course| {
            let prefix = format!("{course}/");
            let selections = selections
                .iter()
                .filter(|s| s.path.trim().starts_with(&prefix))
                .cloned()
                .collect();
            ClassSelection { course, selections }
        })
        .collect())
}

/// The scope a job takes: its class on this computer, the whole library on an SSH worker
/// (remote jobs run one at a time per library, Q10).
fn scope_for(root: &str, course: &str, transport: &WorkerTransport) -> JobScope {
    match transport {
        WorkerTransport::Local => JobScope::Class {
            root: root.to_string(),
            course: course.to_string(),
        },
        WorkerTransport::Ssh { .. } => JobScope::Library {
            root: root.to_string(),
        },
    }
}

fn library_label(root: &str) -> String {
    Path::new(root)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(root)
        .to_string()
}

/// A line for the library-level log (no job): attributed to the library, not to a job.
fn log_library_line(app: &tauri::AppHandle, root: &str, line: &str) {
    use tauri::Emitter;
    let _ = app.emit("arbor://progress", jobs::progress_payload(line, None, root));
}

/// What the log of a job that waits says it waits for. `label` is the job's own class (or the
/// library, on an SSH worker); a job that waits for a library-wide worker command (Replace, New
/// lecture, the auto-names) does not wait for its class, so the line names the library change.
fn queued_log_line(scheduler: &crate::job_scheduler::JobScheduler, ticket: &JobTicket, label: &str) -> String {
    match jobs::queue_reason(scheduler, ticket) {
        jobs::QueueReason::Scope if scheduler.command_running_in(ticket.scope.root()) => {
            jobs::queued_line(jobs::QueueReason::Scope, "the library change in progress")
        }
        reason => jobs::queued_line(reason, label),
    }
}

/// Hand a created job to the scheduler: it starts at once, or waits and says why in its log.
fn submit_and_launch(app: &tauri::AppHandle, ticket: JobTicket, spec: LaunchSpec, label: &str) {
    use tauri::Emitter;
    let hub = app.state::<JobHub>();
    match hub.submit(ticket.clone(), spec, app) {
        Admit::Started => worker::launch_ticket(app.clone(), ticket),
        // Only a library-wide command is refused; a job waits in the queue instead.
        Admit::Refused => {}
        Admit::Queued { .. } => {
            let line = hub.read(|scheduler| queued_log_line(scheduler, &ticket, label));
            let root = ticket.scope.root();
            let _ = jobs::append_event(Path::new(root), &ticket.id, &line);
            let _ = app.emit(
                "arbor://progress",
                jobs::progress_payload(&line, Some(&ticket.id), root),
            );
        }
    }
}

/// The classes with a notebook a cancel left unbuilt, from the worker's plan.
fn classes_with_unbuilt_notebooks(app: &tauri::AppHandle, root: &str) -> Result<Vec<String>, String> {
    let plan = run_worker_json_app(app, &["plan-update", "--root", root])?;
    Ok(plan
        .get("synthesis_pending")
        .and_then(|v| v.as_array())
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default())
}

/// Create one class's Update row and hand it to the scheduler. Returns its job id.
#[allow(clippy::too_many_arguments)]
fn create_and_submit_class_job(
    app: &tauri::AppHandle,
    root: &str,
    model: &str,
    provider_id: &str,
    trigger: JobTrigger,
    transport: &WorkerTransport,
    selected_at: u128,
    class: ClassSelection,
) -> Result<String, String> {
    let plan_json = serde_json::to_string(&serde_json::json!({
        "selections": class.selections,
        "courses": [class.course],
    }))
    .map_err(|e| e.to_string())?;
    let job_id = jobs::create_job_with_status(
        Path::new(root),
        trigger,
        model,
        &plan_json,
        jobs::JobStatus::Queued,
    )?;
    let remote = matches!(transport, WorkerTransport::Ssh { .. });
    let ticket = JobTicket {
        id: job_id.clone(),
        scope: scope_for(root, &class.course, transport),
        selected_at,
        kind: JobKind::Update,
        trigger,
    };
    let waits_for = if remote {
        library_label(root)
    } else {
        class.course.clone()
    };
    let spec = LaunchSpec::Update {
        root: root.to_string(),
        model: model.to_string(),
        provider: provider_id.to_string(),
        selections: class.selections,
        courses: vec![class.course],
        trigger,
        transport: transport.clone(),
    };
    submit_and_launch(app, ticket, spec, &waits_for);
    Ok(job_id)
}

/// Start an Update: one job per class, each running at the same time as the others unless
/// its class is busy, in which case it waits its turn. Returns one job id per job created.
/// With no files it rebuilds the class notebooks a cancel left unbuilt, one job per class.
/// A folder-watch trigger for a class that already has a waiting watch job adds its files to
/// that job instead of making another (a local watch job plans its files when it starts; a
/// remote one runs the files it holds).
#[tauri::command]
pub async fn start_update(
    app: tauri::AppHandle,
    root: String,
    model: String,
    selections: Vec<Selection>,
    trigger: Option<String>,
    provider: Option<String>,
) -> Result<Vec<String>, String> {
    spawn_blocking_cmd(move || {
        let settings = settings::load(&app);
        let transport = settings::transport_for_root(&settings, &root)?;
        let remote = matches!(transport, WorkerTransport::Ssh { .. });
        remote_update_needs_files(remote, selections.len())?;
        let provider_id = default_provider_id(provider);
        let label = settings::provider_label(&provider_id);
        let auth = cached_auth(&app, &transport, &provider_id, false)?;
        let authenticated = auth
            .get("authenticated")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        if !authenticated {
            let reason = auth
                .get("reason")
                .and_then(|v| v.as_str())
                .map(str::to_string)
                .unwrap_or_else(|| format!("{label} is not authenticated"));
            return Err(reason);
        }

        let classes = if selections.is_empty() {
            classes_with_unbuilt_notebooks(&app, &root)?
                .into_iter()
                .map(|course| ClassSelection {
                    course,
                    selections: Vec::new(),
                })
                .collect()
        } else {
            split_selections_by_class(&selections)?
        };

        let hub = app.state::<JobHub>();
        hub.refresh_conflict_hold(&root, &app);
        let trigger = JobTrigger::from_arg(trigger.as_deref());
        let selected_at = jobs::now_nanos();
        let mut job_ids = Vec::new();
        for class in classes {
            if trigger == JobTrigger::Watch
                && hub.merge_into_queued_watch_job(&root, &class.course, &class.selections)
            {
                log_library_line(
                    &app,
                    &root,
                    &format!(
                        "Folder watch: {} already queued; new files will be included.",
                        class.course
                    ),
                );
                continue;
            }
            let course = class.course.clone();
            let started = create_and_submit_class_job(
                &app,
                &root,
                &model,
                &provider_id,
                trigger,
                &transport,
                selected_at,
                class,
            );
            match started {
                Ok(job_id) => job_ids.push(job_id),
                // Jobs already submitted keep running: hand their ids back and say what failed.
                Err(error) if !job_ids.is_empty() => {
                    log_library_line(&app, &root, &format!("Could not start {course}: {error}"));
                    break;
                }
                Err(error) => return Err(error),
            }
        }
        Ok(job_ids)
    })
    .await
}

#[tauri::command]
pub async fn start_study_job(
    app: tauri::AppHandle,
    root: String,
    course: String,
    skill: String,
    force: Option<bool>,
    model: Option<String>,
    provider: Option<String>,
    digests: Option<Vec<String>>,
    from_text: Option<String>,
    thorough: Option<bool>,
) -> Result<String, String> {
    spawn_blocking_cmd(move || {
        let force = force.unwrap_or(false);
        let thorough = thorough.unwrap_or(false);
        let model = worker::normalize_study_model(model);
        let settings = settings::load(&app);
        let transport = settings::transport_for_root(&settings, &root)?;
        let provider_id = default_provider_id(provider);
        let label = settings::provider_label(&provider_id);
        if model.is_some() {
            let auth = cached_auth(&app, &transport, &provider_id, false)?;
            let authenticated = auth
                .get("authenticated")
                .and_then(|value| value.as_bool())
                .unwrap_or(false);
            if !authenticated {
                return Err(auth
                    .get("reason")
                    .and_then(|value| value.as_str())
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("{label} is not authenticated")));
            }
        }
        let knowledge_root = Path::new(&root);
        let from_text_body =
            worker::resolve_study_from_text(&skill, &digests, from_text.as_deref())?;
        let remote_full_when_empty = matches!(&transport, WorkerTransport::Ssh { .. })
            && from_text_body.is_none();
        let (resolved_digests, remote_full) = worker::resolve_study_job_digests(
            knowledge_root,
            &course,
            &skill,
            digests.clone(),
            remote_full_when_empty,
        )?;
        let plan_json = serde_json::to_string(&serde_json::json!({
            "course": course,
            "skill": skill,
            "force": force,
            "thorough": thorough,
            "digests": resolved_digests,
        }))
        .map_err(|e| e.to_string())?;
        // The from-text temp file belongs to the launch spec from here: it is deleted when the
        // job ends, is cancelled while waiting, or this function fails before submitting.
        let from_text_file = match from_text_body {
            Some(text) => {
                let app_data = app.path().app_data_dir().map_err(|e| e.to_string())?;
                Some(RemoveOnDrop(worker::write_from_text_temp(&app_data, &text)?))
            }
            None => None,
        };
        let hub = app.state::<JobHub>();
        hub.refresh_conflict_hold(&root, &app);
        let job_id = jobs::create_job_with_status(
            knowledge_root,
            JobTrigger::Study,
            model.as_deref().unwrap_or("fake"),
            &plan_json,
            jobs::JobStatus::Queued,
        )?;
        let ticket = JobTicket {
            id: job_id.clone(),
            scope: scope_for(&root, &course, &transport),
            selected_at: jobs::now_nanos(),
            kind: JobKind::Study,
            trigger: JobTrigger::Study,
        };
        let waits_for = if matches!(transport, WorkerTransport::Local) {
            course.clone()
        } else {
            library_label(&root)
        };
        let spec = LaunchSpec::Study {
            root: root.clone(),
            course,
            skill,
            force,
            thorough,
            digests: resolved_digests.unwrap_or_default(),
            remote_full,
            model: model.unwrap_or_default(),
            provider: provider_id,
            from_text_file,
            transport,
        };
        submit_and_launch(&app, ticket, spec, &waits_for);
        Ok(job_id)
    })
    .await
}

/// Tell a running job's worker to stop: its cancel file (local worker and the remote job's
/// pre-start check) and its kill handle (remote worker).
fn signal_running_job(job_id: &str) {
    let _ = std::fs::write(worker::cancel_file_path(job_id), b"stop");
    crate::remote_job::cancel_remote_job(job_id);
}

/// Cancel one job: a waiting one is removed from the queue at once and ends cancelled; a
/// running one is told to stop and ends cancelled when its worker does.
fn cancel_one_job(app: &tauri::AppHandle, job_id: &str) {
    let hub = app.state::<JobHub>();
    if let Some(next) = hub.cancel_queued_job(job_id, app) {
        worker::advance(app, next);
        return;
    }
    if hub.read(|scheduler| scheduler.running_ticket(job_id)).is_some() {
        signal_running_job(job_id);
    }
}

fn cancel_every_job(app: &tauri::AppHandle) {
    let hub = app.state::<JobHub>();
    for ticket in hub.queued_tickets() {
        cancel_one_job(app, &ticket.id);
    }
    for job_id in hub.read(|scheduler| scheduler.running_ids()) {
        signal_running_job(&job_id);
    }
    crate::remote_job::cancel_all_remote();
}

#[tauri::command]
pub async fn cancel_job(app: tauri::AppHandle, job_id: String) -> Result<(), String> {
    spawn_blocking_cmd_unit(move || {
        cancel_one_job(&app, &job_id);
        Ok(())
    })
    .await
}

#[tauri::command]
pub async fn cancel_all_jobs(app: tauri::AppHandle) -> Result<(), String> {
    spawn_blocking_cmd_unit(move || {
        cancel_every_job(&app);
        Ok(())
    })
    .await
}

#[tauri::command]
pub async fn open_folder(path: String) -> Result<(), String> {
    spawn_blocking_cmd_unit(move || {
        #[cfg(target_os = "macos")]
        let program = "open";
        #[cfg(target_os = "linux")]
        let program = "xdg-open";
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        return Err("open_folder not supported on this platform".into());

        Command::new(program)
            .arg(&path)
            .spawn()
            .map(|_| ())
            .map_err(|e| e.to_string())
    })
    .await
}

#[tauri::command]
pub async fn init_knowledge_repo(path: String) -> Result<bool, String> {
    spawn_blocking_cmd(move || {
        let root = Path::new(&path);
        if !root.is_dir() {
            return Err(format!("Not a folder: {path}"));
        }
        jobs::ensure_db(root)?;
        if root.join(".git").exists() {
            return Ok(false);
        }
        let run = |args: &[&str]| -> Result<(), String> {
            let out = Command::new("git")
                .arg("-C")
                .arg(&path)
                .args(args)
                .output()
                .map_err(|e| e.to_string())?;
            if out.status.success() {
                Ok(())
            } else {
                Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
            }
        };
        run(&["init"])?;
        run(&[
            "commit",
            "--allow-empty",
            "-m",
            "Initialize Arbor knowledge library",
        ])?;
        Ok(true)
    })
    .await
}
