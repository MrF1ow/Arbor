use crate::auth_cache;
use crate::db;
use crate::usage_cache;
use crate::job_scheduler::{Admit, JobKind, JobScope, JobTicket, LaunchSpec, RemoveOnDrop};
use crate::jobs::{self, JobHub, JobTrigger, ManualSync};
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

fn unique_dest(dir: &Path, file_name: &std::ffi::OsStr) -> PathBuf {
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
        let candidate = dir.join(name);
        if !candidate.exists() {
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

#[tauri::command]
pub async fn import_sources(
    root: String,
    course: String,
    paths: Vec<String>,
    subfolder: Option<String>,
) -> Result<Vec<String>, String> {
    spawn_blocking_cmd(move || {
        validate_path_component(&course, "course name")?;
        let course_dir = Path::new(&root).join(&course);
        if !course_dir.is_dir() {
            return Err(format!("Class not found: {course}"));
        }
        let subfolder_name = subfolder.as_deref();
        if let Some(sub) = subfolder_name {
            validate_import_subfolder(sub)?;
        }
        let mut dest_dir = course_dir;
        if let Some(sub) = subfolder_name {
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
        if subfolder_name.is_some() && !dest_dir.is_dir() {
            std::fs::create_dir_all(&dest_dir).map_err(|e| e.to_string())?;
        }
        let mut imported = Vec::new();
        let mut used_names: HashSet<String> = HashSet::new();
        for src in paths {
            let src_path = Path::new(&src);
            let file_name = src_path
                .file_name()
                .ok_or_else(|| format!("Invalid path: {src}"))?;
            let name_key = file_name.to_string_lossy().to_ascii_lowercase();
            if path_is_under(src_path, &dest_dir) {
                imported.push(file_name.to_string_lossy().into_owned());
                used_names.insert(name_key);
                continue;
            }
            let dest = if used_names.contains(&name_key) {
                unique_dest(&dest_dir, file_name)
            } else {
                dest_dir.join(file_name)
            };
            std::fs::copy(src_path, &dest).map_err(|e| e.to_string())?;
            let out_name = dest_file_name(&dest)?;
            used_names.insert(name_key);
            imported.push(out_name);
        }
        Ok(imported)
    })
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
            let mutex = crate::GIT_IDENTITY_TEST_LOCK.lock().unwrap();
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
            let mutex = crate::GIT_IDENTITY_TEST_LOCK.lock().unwrap();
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
    fn import_sources_subfolder_rejects_missing_class_before_mkdir() {
        let root = temp_root("import-no-class");
        let src = root.join("inbox").join("lecture.pdf");
        fs::create_dir_all(src.parent().unwrap()).unwrap();
        fs::write(&src, b"%PDF").unwrap();
        for bad_sub in ["Unit 2", "study"] {
            let err = block_on_cmd(import_sources(
                root.to_string_lossy().into_owned(),
                "NoSuch".into(),
                vec![src.to_string_lossy().into_owned()],
                Some(bad_sub.into()),
            ))
            .unwrap_err();
            assert!(err.contains("Class not found"), "{err}");
            assert!(!root.join("NoSuch").exists());
        }
    }

    #[test]
    fn import_sources_subfolder_copies_and_validates() {
        let root = temp_root("import-sub");
        let course = root.join("Biology");
        fs::create_dir_all(&course).unwrap();
        let src = root.join("inbox").join("lecture.pdf");
        fs::create_dir_all(src.parent().unwrap()).unwrap();
        fs::write(&src, b"%PDF").unwrap();

        let imported = block_on_cmd(import_sources(
            root.to_string_lossy().into_owned(),
            "Biology".into(),
            vec![src.to_string_lossy().into_owned()],
            Some("Unit 2".into()),
        ))
        .unwrap();
        assert_eq!(imported, vec!["lecture.pdf"]);
        assert!(course.join("Unit 2").join("lecture.pdf").is_file());

        for bad in ["../x", "a/b", ".hidden", "study"] {
            let err = block_on_cmd(import_sources(
                root.to_string_lossy().into_owned(),
                "Biology".into(),
                vec![src.to_string_lossy().into_owned()],
                Some(bad.into()),
            ))
            .unwrap_err();
            assert!(!err.is_empty(), "expected error for {bad}");
        }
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
    fn import_sources_copies_supported_files_and_replaces_same_name() {
        let root = temp_root("import");
        let course = root.join("Biology");
        fs::create_dir_all(&course).unwrap();
        let src_dir = root.join("inbox");
        fs::create_dir_all(&src_dir).unwrap();
        let first = src_dir.join("lecture.pdf");
        fs::write(&first, b"%PDF").unwrap();

        let imported = block_on_cmd(import_sources(
            root.to_string_lossy().into_owned(),
            "Biology".into(),
            vec![first.to_string_lossy().into_owned()],
            None,
        ))
        .unwrap();
        assert_eq!(imported, vec!["lecture.pdf"]);
        assert!(course.join("lecture.pdf").is_file());

        fs::write(&first, b"%PDF-v2").unwrap();
        let again = block_on_cmd(import_sources(
            root.to_string_lossy().into_owned(),
            "Biology".into(),
            vec![first.to_string_lossy().into_owned()],
            None,
        ))
        .unwrap();
        assert_eq!(again, vec!["lecture.pdf"]);
        assert_eq!(fs::read(course.join("lecture.pdf")).unwrap(), b"%PDF-v2");
        assert!(!course.join("lecture-2.pdf").exists());
        assert!(block_on_cmd(import_sources(
            root.to_string_lossy().into_owned(),
            "Biology".into(),
            vec![src_dir.join("notes.txt").to_string_lossy().into_owned()],
            None,
        ))
        .is_err());
    }

    #[test]
    fn import_sources_replaces_existing_same_named_file() {
        let root = temp_root("import-replace");
        let course = root.join("Clin Med 2");
        fs::create_dir_all(&course).unwrap();
        fs::write(course.join("Clin Med 1.pdf"), b"%PDF-old").unwrap();

        let inbox = root.join("inbox");
        fs::create_dir_all(&inbox).unwrap();
        let incoming = inbox.join("Clin Med 1.pdf");
        fs::write(&incoming, b"%PDF-new").unwrap();

        let imported = block_on_cmd(import_sources(
            root.to_string_lossy().into_owned(),
            "Clin Med 2".into(),
            vec![incoming.to_string_lossy().into_owned()],
            None,
        ))
        .unwrap();

        assert_eq!(imported, vec!["Clin Med 1.pdf"]);
        assert_eq!(
            fs::read(course.join("Clin Med 1.pdf")).unwrap(),
            b"%PDF-new"
        );
        assert!(!course.join("Clin Med 1-2.pdf").exists());
    }

    #[test]
    fn import_sources_skips_copy_when_file_already_in_course() {
        let root = temp_root("import-inplace");
        let course = root.join("Clin Med 2");
        fs::create_dir_all(&course).unwrap();
        let existing = course.join("Clin Med 1.pdf");
        fs::write(&existing, b"%PDF-existing").unwrap();

        let imported = block_on_cmd(import_sources(
            root.to_string_lossy().into_owned(),
            "Clin Med 2".into(),
            vec![existing.to_string_lossy().into_owned()],
            None,
        ))
        .unwrap();

        assert_eq!(imported, vec!["Clin Med 1.pdf"]);
        assert_eq!(fs::read(&existing).unwrap(), b"%PDF-existing");
        assert!(!course.join("Clin Med 1-2.pdf").exists());
        let pdf_count = fs::read_dir(&course)
            .unwrap()
            .filter(|e| {
                e.as_ref()
                    .ok()
                    .and_then(|e| e.path().extension().map(|x| x == "pdf"))
                    .unwrap_or(false)
            })
            .count();
        assert_eq!(pdf_count, 1);
    }

    #[test]
    fn import_sources_skips_nested_file_already_in_course() {
        let root = temp_root("import-nested");
        let course = root.join("Biology");
        let nested = course.join("inbox");
        fs::create_dir_all(&nested).unwrap();
        let existing = nested.join("lecture.pdf");
        fs::write(&existing, b"%PDF-nested").unwrap();

        let imported = block_on_cmd(import_sources(
            root.to_string_lossy().into_owned(),
            "Biology".into(),
            vec![existing.to_string_lossy().into_owned()],
            None,
        ))
        .unwrap();

        assert_eq!(imported, vec!["lecture.pdf"]);
        assert!(!course.join("lecture.pdf").exists());
        assert_eq!(fs::read(&existing).unwrap(), b"%PDF-nested");
    }

    #[test]
    fn import_sources_unique_names_only_for_same_batch() {
        let root = temp_root("import-batch");
        let course = root.join("Biology");
        fs::create_dir_all(&course).unwrap();
        let a = root.join("a");
        let b = root.join("b");
        fs::create_dir_all(&a).unwrap();
        fs::create_dir_all(&b).unwrap();
        fs::write(a.join("lecture.pdf"), b"%PDF-a").unwrap();
        fs::write(b.join("lecture.pdf"), b"%PDF-b").unwrap();

        let imported = block_on_cmd(import_sources(
            root.to_string_lossy().into_owned(),
            "Biology".into(),
            vec![
                a.join("lecture.pdf").to_string_lossy().into_owned(),
                b.join("lecture.pdf").to_string_lossy().into_owned(),
            ],
            None,
        ))
        .unwrap();

        assert_eq!(imported, vec!["lecture.pdf", "lecture-2.pdf"]);
        assert_eq!(fs::read(course.join("lecture.pdf")).unwrap(), b"%PDF-a");
        assert_eq!(fs::read(course.join("lecture-2.pdf")).unwrap(), b"%PDF-b");
    }

    #[test]
    fn import_sources_unique_names_ignore_case_in_same_batch() {
        let root = temp_root("import-case");
        let course = root.join("Biology");
        fs::create_dir_all(&course).unwrap();
        let a = root.join("a");
        let b = root.join("b");
        fs::create_dir_all(&a).unwrap();
        fs::create_dir_all(&b).unwrap();
        fs::write(a.join("Lecture.pdf"), b"%PDF-a").unwrap();
        fs::write(b.join("lecture.pdf"), b"%PDF-b").unwrap();

        let imported = block_on_cmd(import_sources(
            root.to_string_lossy().into_owned(),
            "Biology".into(),
            vec![
                a.join("Lecture.pdf").to_string_lossy().into_owned(),
                b.join("lecture.pdf").to_string_lossy().into_owned(),
            ],
            None,
        ))
        .unwrap();

        assert_eq!(imported, vec!["Lecture.pdf", "lecture-2.pdf"]);
        assert_eq!(fs::read(course.join("Lecture.pdf")).unwrap(), b"%PDF-a");
        assert_eq!(fs::read(course.join("lecture-2.pdf")).unwrap(), b"%PDF-b");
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

/// Hand a created job to the scheduler: it starts at once, or waits and says why in its log.
fn submit_and_launch(app: &tauri::AppHandle, ticket: JobTicket, spec: LaunchSpec, label: &str) {
    use tauri::Emitter;
    let hub = app.state::<JobHub>();
    match hub.submit(ticket.clone(), spec, app) {
        Admit::Started => worker::launch_ticket(app.clone(), ticket),
        Admit::Queued { .. } => {
            let reason = hub.read(|scheduler| jobs::queue_reason(scheduler, &ticket));
            let line = jobs::queued_line(reason, label);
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
