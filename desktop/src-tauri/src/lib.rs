mod app_update;
mod auth_cache;
mod usage_cache;
mod usage_log;
mod chat_threads;
mod commands;
mod course_meta;
mod dictation;
mod db;
mod job_scheduler;
mod jobs;
mod secrets;
pub mod linux_graphics;
mod search;
mod settings;
mod watch;
mod transport;
mod remote_job;
mod reading_state;
mod worker;
mod worker_pool;

use jobs::JobHub;
use std::sync::Arc;
#[cfg(test)]
use std::sync::Mutex;

#[cfg(test)]
pub(crate) static GIT_IDENTITY_TEST_LOCK: Mutex<()> = Mutex::new(());
use tauri::Manager;
use worker_pool::WorkerPool;

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let watch_state = Arc::new(watch::WatchState::new());
    let worker_pool = Arc::new(WorkerPool::new());
    tauri::Builder::default()
        .manage(JobHub::new(settings::DEFAULT_MAX_RUNNING_JOBS as usize))
        .manage(watch_state)
        .manage(worker_pool.clone())
        .manage(app_update::AppUpdateState::default())
        .setup({
            let worker_pool = worker_pool.clone();
            move |app| {
                worker_pool.prewarm(&commands::repo_dir(app.handle()));
                // Jobs running at once, and a first look at each library: remove a marker a
                // crash left behind, hold a library with an open sync conflict, and run a
                // sync a UI commit left owed when Arbor last quit.
                let settings = settings::load(app.handle());
                let hub = app.state::<JobHub>();
                let next = hub.set_cap(usize::from(settings.max_running_jobs), app.handle());
                worker::advance(app.handle(), next);
                for entry in &settings.knowledge_roots {
                    let next = hub.startup_library(&entry.path, app.handle());
                    worker::advance(app.handle(), next);
                }
                Ok(())
            }
        })
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .invoke_handler(tauri::generate_handler![
            app_update::app_update_status,
            app_update::app_update_check,
            app_update::app_update_download,
            app_update::app_update_install,
            commands::check_auth,
            commands::read_provider_usage,
            usage_log::usage_summary,
            commands::list_models,
            commands::list_providers,
            commands::plan_update,
            commands::get_settings,
            commands::save_settings,
            commands::test_worker_connection,
            commands::set_provider_secret,
            commands::clear_provider_secret,
            commands::provider_secret_status,
            commands::start_update,
            commands::start_study_job,
            commands::cancel_job,
            commands::cancel_all_jobs,
            commands::open_folder,
            commands::init_knowledge_repo,
            commands::list_jobs,
            commands::get_job_events,
            commands::init_arbor_db,
            commands::search_knowledge,
            commands::reindex_knowledge,
            commands::get_knowledge_settings,
            commands::save_knowledge_settings,
            commands::start_folder_watch,
            commands::list_courses,
            course_meta::read_course_meta,
            course_meta::set_course_meta,
            commands::create_course,
            commands::import_sources,
            commands::classify_import,
            commands::replace_lecture,
            commands::split_source,
            commands::keep_progress,
            commands::apply_auto_names,
            commands::list_digests,
            commands::read_markdown,
            commands::read_study_json,
            commands::read_flashcard_progress,
            commands::write_flashcard_progress,
            commands::read_quiz_progress,
            commands::write_quiz_progress,
            reading_state::read_reading_state,
            reading_state::write_reading_state,
            commands::study_progress,
            commands::study_today,
            commands::study_plan,
            commands::study_plan_toggle,
            commands::study_plan_status,
            commands::append_card,
            commands::rename_lecture,
            commands::study_artifact_stale,
            chat_threads::list_chat_threads,
            chat_threads::create_chat_thread,
            chat_threads::read_chat_thread,
            chat_threads::append_chat_thread_lines,
            chat_threads::rename_chat_thread,
            chat_threads::set_chat_thread_mode,
            chat_threads::delete_chat_thread,
            chat_threads::delete_all_chat_threads,
            commands::start_chat,
            commands::sync_show,
            commands::sync_set_remote,
            commands::sync_set_shared,
            commands::create_shared_library,
            commands::join_library,
            commands::library_show,
            commands::library_set_members,
            commands::library_set_provider,
            commands::sync_now,
            commands::sync_states,
            commands::sync_resolve,
            commands::sync_continue,
            commands::sync_abort,
            commands::read_sync_conflict,
            commands::skill_index,
            commands::skill_install,
            commands::skill_uninstall,
            commands::skill_run,
            dictation::start_dictation,
            dictation::stop_dictation,
            dictation::cancel_dictation,
            dictation::open_privacy_settings,
        ])
        .build(tauri::generate_context!())
        .expect("error while building Arbor")
        .run(|app_handle, event| {
            if let tauri::RunEvent::Exit = event {
                if let Some(pool) = app_handle.try_state::<Arc<WorkerPool>>() {
                    pool.shutdown();
                }
            }
        });
}
