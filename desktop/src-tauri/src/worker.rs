#[allow(unused_imports)]
pub use crate::transport::{
    arbor_known_hosts_path, map_ssh_error, quote_remote_command, quote_remote_token,
    remote_course_dir, remote_knowledge_root, root_id_for, rsync_argv, rsync_remote_spec,
    rsync_ssh_wrapper, ssh_argv, validate_ssh, ValidatedSsh, WorkerTransport,
};

use std::collections::HashSet;
use std::ffi::OsString;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::io::Read;
use std::process::{Command, Stdio};
use std::sync::{Condvar, Mutex, OnceLock};
#[cfg(test)]
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

#[cfg(test)]
pub(crate) static WORKER_ENV_TEST_LOCK: Mutex<()> = Mutex::new(());

pub fn parse_worker_json_output(
    stdout: &str,
    stderr: &str,
    exit_code: Option<i32>,
) -> Result<serde_json::Value, String> {
    let mut last_invalid: Option<(serde_json::Error, String)> = None;
    for line in stdout.lines().rev() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        match serde_json::from_str::<serde_json::Value>(line) {
            Ok(value) => return Ok(value),
            Err(err) => {
                if last_invalid.is_none() {
                    last_invalid = Some((err, line.to_string()));
                }
            }
        }
    }
    if let Some((err, last)) = last_invalid {
        return Err(format!("invalid worker json: {err}: {last}"));
    }
    if let Some(code) = exit_code.filter(|code| *code != 0) {
        let trimmed = stderr.trim();
        let tail = stderr_tail(trimmed, 600);
        return Err(format!("worker failed to start (exit {code}): {tail}"));
    }
    Err(format!("worker produced no output (stderr: {stderr})"))
}

fn stderr_tail(trimmed: &str, max_bytes: usize) -> &str {
    if trimmed.len() <= max_bytes {
        return trimmed;
    }
    let mut start = trimmed.len() - max_bytes;
    while !trimmed.is_char_boundary(start) {
        start += 1;
    }
    &trimmed[start..]
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn extract_login_shell_path(raw: &str) -> Option<String> {
    const START: &str = "__ARBOR_PATH__";
    const END: &str = "__ARBOR_PATH__";
    let start = raw.find(START)? + START.len();
    let end = raw[start..].find(END)? + start;
    let path = raw[start..end].trim();
    if path.is_empty() {
        None
    } else {
        Some(path.to_string())
    }
}

#[cfg(target_os = "macos")]
fn login_shell_path_uncached() -> Option<String> {
    use std::process::{Command, Stdio};

    let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/zsh".to_string());
    let mut child = Command::new(&shell)
        .arg("-ilc")
        .arg("printf \"__ARBOR_PATH__%s__ARBOR_PATH__\" \"$PATH\"")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => {
                let output = child.wait_with_output().ok()?;
                if !output.status.success() {
                    return None;
                }
                return extract_login_shell_path(&String::from_utf8_lossy(&output.stdout));
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(_) => return None,
        }
    }
}

static LOGIN_SHELL_PATH: OnceLock<Option<String>> = OnceLock::new();

fn cached_login_shell_path() -> Option<&'static str> {
    LOGIN_SHELL_PATH
        .get_or_init(|| {
            #[cfg(target_os = "macos")]
            {
                login_shell_path_uncached()
            }
            #[cfg(not(target_os = "macos"))]
            {
                None
            }
        })
        .as_deref()
}

fn push_path_segment(seen: &mut HashSet<String>, parts: &mut Vec<OsString>, segment: &str) {
    if segment.is_empty() || seen.contains(segment) {
        return;
    }
    seen.insert(segment.to_string());
    parts.push(OsString::from(segment));
}

pub fn augmented_path_from(
    home: Option<&str>,
    login_shell: Option<&str>,
    current: Option<&str>,
) -> OsString {
    let mut seen: HashSet<String> = HashSet::new();
    let mut parts: Vec<OsString> = Vec::new();
    if let Some(login) = login_shell.filter(|path| !path.is_empty()) {
        for segment in login.split(':') {
            push_path_segment(&mut seen, &mut parts, segment);
        }
    }
    if let Some(home) = home {
        for sub in [
            ".local/bin",
            ".grok/bin",
            ".claude/local",
            ".npm-global/bin",
            ".bun/bin",
            ".volta/bin",
            ".cargo/bin",
        ] {
            let segment = Path::new(home).join(sub).to_string_lossy().into_owned();
            push_path_segment(&mut seen, &mut parts, &segment);
        }
    }
    push_path_segment(&mut seen, &mut parts, "/opt/homebrew/bin");
    push_path_segment(&mut seen, &mut parts, "/usr/local/bin");
    if let Some(current) = current.filter(|path| !path.is_empty()) {
        for segment in current.split(':') {
            push_path_segment(&mut seen, &mut parts, segment);
        }
    }
    let mut joined = OsString::new();
    for (i, part) in parts.iter().enumerate() {
        if i > 0 {
            joined.push(":");
        }
        joined.push(part);
    }
    joined
}

pub fn sidecar_path_in(dir: &Path) -> Option<PathBuf> {
    let plain = dir.join("arbor-worker");
    if plain.is_file() {
        return Some(plain);
    }
    let entries = std::fs::read_dir(dir).ok()?;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let text = name.to_string_lossy();
        if text.starts_with("arbor-worker-") && entry.path().is_file() {
            return Some(entry.path());
        }
    }
    None
}

/// Search paths for a packaged worker binary, in priority order.
pub fn sidecar_candidates(exe_dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    out.push(
        exe_dir
            .join("../Resources/arbor-worker/arbor-worker")
            .to_path_buf(),
    );
    out.push(exe_dir.join("arbor-worker/arbor-worker"));
    if let Some(onefile) = sidecar_path_in(exe_dir) {
        out.push(onefile);
    }
    out
}

fn first_existing_sidecar(candidates: &[PathBuf]) -> Option<PathBuf> {
    for path in candidates {
        if path.is_file() {
            return path
                .canonicalize()
                .ok()
                .or_else(|| Some(path.to_path_buf()));
        }
    }
    None
}

pub fn process_path_for_spawn() -> OsString {
    augmented_path_from(
        std::env::var("HOME").ok().as_deref(),
        cached_login_shell_path(),
        std::env::var("PATH").ok().as_deref(),
    )
}

fn process_path() -> OsString {
    process_path_for_spawn()
}

/// Env vars a coding-agent terminal sets. The Python worker refuses to run the
/// Claude provider when it sees them (it assumes a nested session), so a
/// desktop app launched from a Claude Code terminal must not pass them on.
pub(crate) const AGENT_ENV_VARS: [&str; 14] = [
    "CLAUDECODE",
    "CLAUDE_CODE_ENTRYPOINT",
    "CLAUDE_CODE_SSE_PORT",
    // Session plumbing of the Claude Code process that launched Arbor: a worker's
    // own `claude` call must not write into that session, reach its socket, or take
    // on its settings (such as its reasoning effort).
    "CLAUDE_CODE_SESSION_ID",
    "CLAUDE_CODE_CHILD_NOTES_DIR",
    "CLAUDE_CODE_MESSAGING_SOCKET",
    "CLAUDE_CODE_MESSAGING_TOKEN",
    "CLAUDE_CODE_CHILD_SESSION",
    "CLAUDE_CODE_SESSION_ATTENDED",
    "CLAUDE_CODE_EXECPATH",
    "CLAUDE_EFFORT",
    "CLAUDE_PID",
    "CLAUDE_AGENT_SDK_VERSION",
    "AI_AGENT",
];

/// Remove the agent env vars from a Command that launches the Python worker.
/// Every worker spawn site calls this once; the worker's own guard is
/// unchanged, so running the worker CLI inside Claude Code still refuses.
pub(crate) fn scrub_agent_env(command: &mut Command) {
    for key in AGENT_ENV_VARS {
        command.env_remove(key);
    }
}

/// The one way to build a Command that launches the Python worker: the program
/// with the agent env vars already scrubbed (Q9).
pub(crate) fn worker_command(program: &str) -> Command {
    let mut command = Command::new(program);
    scrub_agent_env(&mut command);
    command
}

pub fn resolve_worker_argv(
    env: &dyn Fn(&str) -> Option<String>,
    default_python_dir: &str,
    sub_args: &[&str],
    sidecar: Option<&Path>,
) -> Vec<String> {
    if let Some(path) = sidecar {
        if path.is_file() {
            let mut argv = vec![path.to_string_lossy().into_owned()];
            argv.extend(sub_args.iter().map(|s| s.to_string()));
            return argv;
        }
    }
    if let Some(cmd) = env("ARBOR_WORKER_CMD") {
        let mut argv: Vec<String> = cmd.split_whitespace().map(|s| s.to_string()).collect();
        argv.extend(sub_args.iter().map(|s| s.to_string()));
        return argv;
    }
    let python_dir = env("ARBOR_PYTHON_DIR").unwrap_or_else(|| default_python_dir.to_string());
    let mut argv = vec![
        "uv".to_string(),
        "run".to_string(),
        "--project".to_string(),
        python_dir,
        "arbor-worker".to_string(),
    ];
    argv.extend(sub_args.iter().map(|s| s.to_string()));
    argv
}

pub fn packaged_sidecar() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    first_existing_sidecar(&sidecar_candidates(exe.parent()?))
}

#[allow(dead_code)]
pub fn default_python_dir(app_dir: &Path) -> String {
    // Dev assumption: the repo's `python/` dir sits next to `desktop/`.
    app_dir.join("python").to_string_lossy().to_string()
}

pub fn is_arbor_repo(dir: &Path) -> bool {
    let pyproject = dir.join("python").join("pyproject.toml");
    std::fs::read_to_string(pyproject)
        .map(|contents| contents.contains("arbor-worker"))
        .unwrap_or(false)
}

fn absolute_start(start: &Path, current_dir: Option<&Path>) -> PathBuf {
    if start.is_absolute() {
        start.to_path_buf()
    } else if let Some(cwd) = current_dir {
        cwd.join(start)
    } else {
        start.to_path_buf()
    }
}

pub fn find_repo_root(start: &Path) -> Option<PathBuf> {
    start
        .ancestors()
        .find(|dir| is_arbor_repo(dir))
        .map(|dir| dir.to_path_buf())
}

/// Locate the Arbor repo root (the folder that contains `python/`).
///
/// `ARBOR_REPO_DIR` always wins. Otherwise walk up from the crate dir, the
/// executable, the process cwd, and Tauri's resource dir looking for
/// `python/pyproject.toml`. That avoids `tauri dev` treating
/// `src-tauri/target/` as the repo and running `uv --project target/python`.
pub fn resolve_repo_dir(
    env: &dyn Fn(&str) -> Option<String>,
    resource_dir: Option<&Path>,
    current_dir: Option<&Path>,
    current_exe: Option<&Path>,
    cargo_manifest_dir: Option<&Path>,
) -> PathBuf {
    if let Some(dir) = env("ARBOR_REPO_DIR") {
        return PathBuf::from(dir);
    }
    let starts = [cargo_manifest_dir, current_exe, current_dir, resource_dir];
    for start in starts.into_iter().flatten() {
        let abs = absolute_start(start, current_dir);
        if let Some(repo) = find_repo_root(&abs) {
            return repo;
        }
    }
    PathBuf::from(".")
}

pub fn uv_project_missing_error(argv: &[String]) -> Option<String> {
    let project = argv
        .windows(2)
        .find(|pair| pair[0] == "--project")
        .map(|pair| pair[1].as_str())?;
    if Path::new(project).join("pyproject.toml").is_file() {
        None
    } else {
        Some(format!(
            "worker project not found at '{project}'. Set ARBOR_REPO_DIR to the Arbor repo root (the folder that contains python/)."
        ))
    }
}

pub fn worker_deadline(sub_args: &[&str]) -> Duration {
    let sub0 = sub_args.first().copied().unwrap_or("");
    match sub0 {
        "usage" => Duration::from_secs(20),
        "check-auth" => Duration::from_secs(15),
        "list-models" => Duration::from_secs(20),
        "list-providers" => Duration::from_secs(30),
        "sync" if sub_args.iter().any(|arg| *arg == "--show") => Duration::from_secs(30),
        "sync" => Duration::from_secs(120),
        "reindex" => Duration::from_secs(300),
        // Renames files, commits, then reindexes the class.
        "rename-lecture" => Duration::from_secs(120),
        // Reads every picked file that clashes with a source and fingerprints it page by page
        // (a render per page, plus OCR for scanned pages), so the time grows with the page
        // count, not with a fixed amount of work like the 30 s default allows. 10 minutes is
        // twice `reindex`'s and covers several long scanned PDFs; past it the call fails as a
        // whole and nothing is imported, which is the safe outcome (RFC I7).
        "classify-import" => Duration::from_secs(600),
        "skill-install" | "skill-run" => Duration::from_secs(300),
        _ => Duration::from_secs(30),
    }
}

struct WorkerSpawnLimiter {
    active: Mutex<usize>,
    cv: Condvar,
}

static WORKER_SPAWN_LIMITER: OnceLock<WorkerSpawnLimiter> = OnceLock::new();

#[cfg(test)]
static TEST_SPAWN_ACTIVE: AtomicUsize = AtomicUsize::new(0);

#[cfg(test)]
static TEST_SPAWN_HIGH_WATER: AtomicUsize = AtomicUsize::new(0);

fn worker_spawn_limiter() -> &'static WorkerSpawnLimiter {
    WORKER_SPAWN_LIMITER.get_or_init(|| WorkerSpawnLimiter {
        active: Mutex::new(0),
        cv: Condvar::new(),
    })
}

struct WorkerSpawnSlot;

impl Drop for WorkerSpawnSlot {
    fn drop(&mut self) {
        let limiter = worker_spawn_limiter();
        let mut guard = limiter
            .active
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        *guard = guard.saturating_sub(1);
        limiter.cv.notify_all();
        #[cfg(test)]
        TEST_SPAWN_ACTIVE.fetch_sub(1, Ordering::SeqCst);
    }
}

fn acquire_worker_spawn_slot() -> WorkerSpawnSlot {
    const MAX: usize = 3;
    let limiter = worker_spawn_limiter();
    let mut guard = limiter
        .active
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    while *guard >= MAX {
        guard = limiter
            .cv
            .wait(guard)
            .unwrap_or_else(|error| error.into_inner());
    }
    *guard += 1;
    #[cfg(test)]
    {
        let active = TEST_SPAWN_ACTIVE.fetch_add(1, Ordering::SeqCst) + 1;
        let mut high = TEST_SPAWN_HIGH_WATER.load(Ordering::SeqCst);
        while active > high {
            match TEST_SPAWN_HIGH_WATER.compare_exchange_weak(
                high,
                active,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => break,
                Err(next) => high = next,
            }
        }
    }
    drop(guard);
    WorkerSpawnSlot
}

pub(crate) fn kill_worker_tree(child: &mut std::process::Child) {
    #[cfg(unix)]
    {
        // The child leads its own process group (process_group(0) above).
        let pgid = child.id() as libc::pid_t;
        unsafe {
            libc::kill(-pgid, libc::SIGKILL);
        }
    }
    let _ = child.kill();
}

#[cfg(feature = "desktop-runtime")]
pub fn run_worker_json_with_stdin(
    app_dir: &Path,
    sub_args: &[&str],
    stdin_body: &str,
    extra_env: &[(&str, &str)],
    deadline: Duration,
) -> Result<serde_json::Value, String> {
    let _slot = acquire_worker_spawn_slot();
    let perf_start = Instant::now();
    let sub0 = sub_args.first().copied().unwrap_or("");

    let sidecar = if std::env::var("ARBOR_WORKER_NO_SIDECAR").as_deref() == Ok("1") {
        None
    } else {
        packaged_sidecar()
    };
    let argv = resolve_worker_argv(
        &|k| std::env::var(k).ok(),
        &default_python_dir(app_dir),
        sub_args,
        sidecar.as_deref(),
    );
    if let Some(err) = uv_project_missing_error(&argv) {
        return Err(err);
    }
    let mut command = worker_command(&argv[0]);
    command
        .args(&argv[1..])
        .env("PATH", process_path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    crate::secrets::apply_env_pairs(&mut command, extra_env);
    let mut child = command
        .spawn()
        .map_err(|e| format!("failed to launch worker: {e}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        use std::io::Write;
        if let Err(e) = stdin.write_all(stdin_body.as_bytes()) {
            kill_worker_tree(&mut child);
            let _ = child.wait();
            return Err(format!("failed to write worker stdin: {e}"));
        }
    }

    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| "worker stdout unavailable".to_string())?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| "worker stderr unavailable".to_string())?;

    let stdout_handle = thread::spawn(move || {
        let mut buf = Vec::new();
        let mut reader = stdout;
        let _ = reader.read_to_end(&mut buf);
        buf
    });
    let stderr_handle = thread::spawn(move || {
        let mut buf = Vec::new();
        let mut reader = stderr;
        let _ = reader.read_to_end(&mut buf);
        buf
    });

    let poll = Duration::from_millis(10);
    let deadline_at = Instant::now() + deadline;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if Instant::now() >= deadline_at {
                    kill_worker_tree(&mut child);
                    let _ = child.wait();
                    drop(stdout_handle);
                    drop(stderr_handle);
                    if std::env::var("ARBOR_PERF").as_deref() == Ok("1") {
                        eprintln!(
                            "[arbor-perf] {sub0} {}ms exit=timeout",
                            perf_start.elapsed().as_millis()
                        );
                    }
                    let secs = deadline.as_secs();
                    return Err(format!("worker timed out after {secs}s: {sub0}"));
                }
                thread::sleep(poll);
            }
            Err(error) => {
                let _ = stdout_handle.join();
                let _ = stderr_handle.join();
                return Err(format!("failed waiting on worker: {error}"));
            }
        }
    };

    let stdout_bytes = stdout_handle
        .join()
        .map_err(|_| "worker stdout reader panicked".to_string())?;
    let stderr_bytes = stderr_handle
        .join()
        .map_err(|_| "worker stderr reader panicked".to_string())?;
    let exit_code = status.code();
    parse_worker_json_output(
        &String::from_utf8_lossy(&stdout_bytes),
        &String::from_utf8_lossy(&stderr_bytes),
        exit_code,
    )
}

pub fn run_worker_json_with_deadline(
    app_dir: &Path,
    sub_args: &[&str],
    extra_env: &[(&str, &str)],
    deadline: Duration,
) -> Result<serde_json::Value, String> {
    let _slot = acquire_worker_spawn_slot();
    let perf_start = Instant::now();
    let sub0 = sub_args.first().copied().unwrap_or("");

    let sidecar = if std::env::var("ARBOR_WORKER_NO_SIDECAR").as_deref() == Ok("1") {
        None
    } else {
        packaged_sidecar()
    };
    let argv = resolve_worker_argv(
        &|k| std::env::var(k).ok(),
        &default_python_dir(app_dir),
        sub_args,
        sidecar.as_deref(),
    );
    if let Some(err) = uv_project_missing_error(&argv) {
        return Err(err);
    }
    let mut command = worker_command(&argv[0]);
    command
        .args(&argv[1..])
        .env("PATH", process_path())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // Own process group, so a timeout also kills grandchildren (uv's python,
    // the onefile bootloader's child) that would otherwise hold the pipes open.
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    crate::secrets::apply_env_pairs(&mut command, extra_env);
    let mut child = command
        .spawn()
        .map_err(|e| format!("failed to launch worker: {e}"))?;

    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| "worker stdout unavailable".to_string())?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| "worker stderr unavailable".to_string())?;

    let stdout_handle = thread::spawn(move || {
        let mut buf = Vec::new();
        let mut reader = stdout;
        let _ = reader.read_to_end(&mut buf);
        buf
    });
    let stderr_handle = thread::spawn(move || {
        let mut buf = Vec::new();
        let mut reader = stderr;
        let _ = reader.read_to_end(&mut buf);
        buf
    });

    let poll = Duration::from_millis(10);
    let deadline_at = Instant::now() + deadline;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if Instant::now() >= deadline_at {
                    kill_worker_tree(&mut child);
                    let _ = child.wait();
                    // Don't join the readers: a surviving grandchild could keep
                    // the pipes open. They exit on EOF by themselves.
                    drop(stdout_handle);
                    drop(stderr_handle);
                    if std::env::var("ARBOR_PERF").as_deref() == Ok("1") {
                        eprintln!(
                            "[arbor-perf] {sub0} {}ms exit=timeout",
                            perf_start.elapsed().as_millis()
                        );
                    }
                    let secs = deadline.as_secs();
                    return Err(format!("worker timed out after {secs}s: {sub0}"));
                }
                thread::sleep(poll);
            }
            Err(error) => {
                let _ = stdout_handle.join();
                let _ = stderr_handle.join();
                return Err(format!("failed waiting on worker: {error}"));
            }
        }
    };

    let stdout_bytes = stdout_handle
        .join()
        .map_err(|_| "worker stdout reader panicked".to_string())?;
    let stderr_bytes = stderr_handle
        .join()
        .map_err(|_| "worker stderr reader panicked".to_string())?;
    let exit_code = status.code();
    let result = parse_worker_json_output(
        &String::from_utf8_lossy(&stdout_bytes),
        &String::from_utf8_lossy(&stderr_bytes),
        exit_code,
    );
    if std::env::var("ARBOR_PERF").as_deref() == Ok("1") {
        eprintln!(
            "[arbor-perf] {sub0} {}ms exit={}",
            perf_start.elapsed().as_millis(),
            exit_code.unwrap_or(-1)
        );
    }
    result
}

#[cfg(feature = "desktop-runtime")]
pub fn run_worker_json(
    app_dir: &Path,
    sub_args: &[&str],
    extra_env: &[(&str, &str)],
) -> Result<serde_json::Value, String> {
    run_worker_json_with_deadline(app_dir, sub_args, extra_env, worker_deadline(sub_args))
}

/// A job id as it appears in a temp file name: only letters, digits, `-` and `_`.
fn job_file_stem(job_id: &str) -> String {
    job_id
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
        .collect()
}

/// The file whose presence tells one job's worker to stop. One per job, so cancelling
/// a job never stops another.
#[cfg(feature = "desktop-runtime")]
pub fn cancel_file_path(job_id: &str) -> PathBuf {
    std::env::temp_dir().join(format!("arbor-cancel-{}.flag", job_file_stem(job_id)))
}

/// The plan file one Update job's worker reads (`--plan`).
#[cfg(feature = "desktop-runtime")]
pub fn plan_file_path(job_id: &str) -> PathBuf {
    std::env::temp_dir().join(format!("arbor-plan-{}.json", job_file_stem(job_id)))
}

pub const FROM_TEXT_MAX_CHARS: usize = 20_000;

#[cfg(feature = "desktop-runtime")]
pub fn write_from_text_temp(app_data_dir: &std::path::Path, text: &str) -> Result<PathBuf, String> {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static FROM_TEXT_COUNTER: AtomicUsize = AtomicUsize::new(0);
    let temp_dir = app_data_dir.join("temp");
    std::fs::create_dir_all(&temp_dir).map_err(|e| e.to_string())?;
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|e| e.to_string())?
        .as_nanos();
    let counter = FROM_TEXT_COUNTER.fetch_add(1, Ordering::Relaxed);
    let path = temp_dir.join(format!(
        "arbor-from-text-{}-{}-{nanos}.txt",
        std::process::id(),
        counter
    ));
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .mode(0o600)
            .open(&path)
            .map_err(|e| e.to_string())?;
        if let Err(e) = file.write_all(text.as_bytes()) {
            let _ = std::fs::remove_file(&path);
            return Err(e.to_string());
        }
    }
    #[cfg(not(unix))]
    {
        std::fs::write(&path, text.as_bytes()).map_err(|e| e.to_string())?;
    }
    Ok(path)
}

pub fn normalize_study_model(model: Option<String>) -> Option<String> {
    model
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

fn study_skill_accepts_digests(skill: &str) -> bool {
    matches!(skill, "flashcards" | "quiz")
}

pub fn resolve_study_from_text(
    skill: &str,
    digests: &Option<Vec<String>>,
    from_text: Option<&str>,
) -> Result<Option<String>, String> {
    let Some(text) = from_text else {
        return Ok(None);
    };
    if text.chars().all(char::is_whitespace) {
        return Err("from-text is empty".to_string());
    }
    if !study_skill_accepts_digests(skill) {
        return Err("from-text is only supported for flashcards and quiz".to_string());
    }
    let list = digests
        .as_ref()
        .filter(|forms| !forms.is_empty())
        .ok_or_else(|| "from-text requires at least one digest".to_string())?;
    let _ = list;
    let char_count = text.chars().count();
    if char_count > FROM_TEXT_MAX_CHARS {
        return Err(format!(
            "from-text exceeds {FROM_TEXT_MAX_CHARS} characters ({char_count} given)"
        ));
    }
    Ok(Some(text.to_string()))
}

pub fn resolve_study_job_digests(
    knowledge_root: &std::path::Path,
    course: &str,
    skill: &str,
    digests: Option<Vec<String>>,
    remote_full_when_empty: bool,
) -> Result<(Option<Vec<String>>, bool), String> {
    use crate::reading_state::validate_digest_path;
    if !study_skill_accepts_digests(skill) {
        return Ok((None, false));
    }
    let remote_full = remote_full_when_empty && study_skill_accepts_digests(skill);
    let list = digests.filter(|forms| !forms.is_empty());
    match list {
        Some(list) => {
            for form in &list {
                validate_digest_path(form)?;
                let prefix = format!("{course}/");
                if !form.starts_with(&prefix) {
                    return Err(format!("digest is not in course {course}: {form}"));
                }
            }
            Ok((Some(list), false))
        }
        None => {
            if remote_full {
                let forms = course_digest_forms(knowledge_root, course)?;
                Ok((Some(forms), true))
            } else {
                Ok((None, false))
            }
        }
    }
}

pub fn course_digest_forms(root: &std::path::Path, course: &str) -> Result<Vec<String>, String> {
    use crate::reading_state::validate_digest_path;
    let digests_dir = root.join(course).join("digests");
    if !digests_dir.is_dir() {
        return Err(format!("course has no digests: {course}"));
    }
    let mut names = Vec::new();
    for entry in std::fs::read_dir(&digests_dir).map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| e.to_string())?;
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) != Some("md") {
            continue;
        }
        let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        names.push(name.to_string());
    }
    names.sort();
    let mut forms = Vec::new();
    for name in names {
        let form = format!("{course}/digests/{name}");
        validate_digest_path(&form)?;
        forms.push(form);
    }
    Ok(forms)
}

fn effective_provider_id(provider_id: &str) -> &str {
    if provider_id.is_empty() {
        "codex"
    } else {
        provider_id
    }
}

pub fn update_sub_args(
    root: &str,
    model: &str,
    provider_id: &str,
    cancel_file: &str,
    plan_file: &str,
) -> Vec<String> {
    vec![
        "update".to_string(),
        "--root".to_string(),
        root.to_string(),
        "--provider".to_string(),
        effective_provider_id(provider_id).to_string(),
        "--model".to_string(),
        model.to_string(),
        "--cancel-file".to_string(),
        cancel_file.to_string(),
        "--plan".to_string(),
        plan_file.to_string(),
        // Rust commits what the run wrote (`commit-written`), under the library's one commit
        // lock, and syncs once when the library's jobs end.
        "--no-commit".to_string(),
    ]
}

pub fn generate_sub_args(
    root: &str,
    course: &str,
    skill: &str,
    force: bool,
    thorough: bool,
    model: Option<String>,
    provider_id: &str,
    digests: Option<&[String]>,
    remote_full: bool,
    from_text_file: Option<&str>,
    cancel_file: Option<&str>,
) -> Vec<String> {
    let mut sub_args = vec![
        "generate".to_string(),
        "--root".to_string(),
        root.to_string(),
        "--course".to_string(),
        course.to_string(),
        "--skill".to_string(),
        skill.to_string(),
        "--no-commit".to_string(),
    ];
    if let Some(path) = cancel_file {
        sub_args.push("--cancel-file".to_string());
        sub_args.push(path.to_string());
    }
    if force {
        sub_args.push("--force".to_string());
    }
    if study_skill_accepts_digests(skill) {
        if let Some(list) = digests {
            if !list.is_empty() {
                sub_args.push("--digests".to_string());
                sub_args.push(list.join(","));
            }
        }
        if remote_full {
            sub_args.push("--full".to_string());
        }
        // The whole-class deck or quiz that covers every topic (one pass per lecture).
        if thorough {
            sub_args.push("--thorough".to_string());
        }
    }
    if let Some(path) = from_text_file {
        sub_args.push("--from-text-file".to_string());
        sub_args.push(path.to_string());
    }
    if let Some(model) = normalize_study_model(model) {
        sub_args.extend([
            "--provider".to_string(),
            effective_provider_id(provider_id).to_string(),
            "--model".to_string(),
            model,
        ]);
    } else {
        sub_args.extend(["--provider".to_string(), "fake".to_string()]);
    }
    sub_args
}

/// What one worker process did. `exit_code` is the worker's own (-1 when it never ran).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobProcessOutcome {
    pub exit_code: i32,
    /// Every path the worker listed in a `commit_paths` event.
    pub commit_paths: Vec<String>,
    /// `commit` ran and succeeded.
    pub committed: bool,
    /// `commit` ran and failed: the digests are on disk but not in git.
    pub commit_error: Option<String>,
    /// The last line the worker printed (or the error line for an early exit).
    pub terminal_line: String,
}

fn parse_commit_paths(line: &str, into: &mut Vec<String>) {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(line) else {
        return;
    };
    if value.get("type").and_then(|t| t.as_str()) != Some("commit_paths") {
        return;
    }
    if let Some(paths) = value.get("paths").and_then(|p| p.as_array()) {
        into.extend(paths.iter().filter_map(|p| p.as_str().map(str::to_string)));
    }
}

/// Run one job's worker to the end: stream every stdout line to `on_line`, collect the
/// `commit_paths` it announces, and once it has exited call `commit` with them whenever
/// it announced any, whatever the exit code (a partly failed Update still keeps its good
/// digests, Q20). A worker that cannot start (uv project missing, spawn failure) still
/// returns an outcome with an `error` line, so the caller always ends the job.
pub fn run_job_process(
    argv: &[String],
    env: &[(&str, &str)],
    mut on_line: impl FnMut(&str),
    mut commit: impl FnMut(&[String]) -> Result<(), String>,
) -> JobProcessOutcome {
    let mut early_exit = |message: String| {
        let line = serde_json::json!({ "type": "error", "message": message }).to_string();
        on_line(&line);
        JobProcessOutcome {
            exit_code: -1,
            commit_paths: Vec::new(),
            committed: false,
            commit_error: None,
            terminal_line: line,
        }
    };
    if let Some(err) = uv_project_missing_error(argv) {
        return early_exit(err);
    }
    let Some(program) = argv.first() else {
        return early_exit("failed to launch worker: empty command".to_string());
    };
    let mut command = worker_command(program);
    command
        .args(&argv[1..])
        .env("PATH", process_path())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    crate::secrets::apply_env_pairs(&mut command, env);
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(e) => return early_exit(format!("failed to launch worker: {e}")),
    };
    // Nothing reads stderr, so drain it: a chatty worker must not block on a full pipe.
    let stderr_drain = child.stderr.take().map(|mut err| {
        thread::spawn(move || {
            let _ = std::io::copy(&mut err, &mut std::io::sink());
        })
    });

    let mut terminal_line = String::new();
    let mut commit_paths = Vec::new();
    if let Some(stdout) = child.stdout.take() {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            parse_commit_paths(&line, &mut commit_paths);
            on_line(&line);
            terminal_line = line;
        }
    }
    let exit_code = child.wait().ok().and_then(|s| s.code()).unwrap_or(-1);
    if let Some(drain) = stderr_drain {
        let _ = drain.join();
    }

    let mut committed = false;
    let mut commit_error = None;
    if !commit_paths.is_empty() {
        match commit(&commit_paths) {
            Ok(()) => committed = true,
            Err(e) => commit_error = Some(e),
        }
    }
    JobProcessOutcome {
        exit_code,
        commit_paths,
        committed,
        commit_error,
        terminal_line,
    }
}

/// Sync outcome as the scheduler needs it, from one `sync` worker call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncRun {
    pub outcome: crate::job_scheduler::SyncOutcome,
    /// The `sync_conflict` event line to forward to the UI so its dialog opens.
    pub conflict_line: Option<String>,
    /// Shown as a sync warning when the sync failed (never a job failure).
    pub warning: Option<String>,
    /// A `sync_done` event line to forward when a clean sync changed HEAD (it pulled
    /// commits), so the UI reloads the library the way it did when the worker synced
    /// inside the job stream.
    pub done_line: Option<String>,
}

/// The worker call that runs a library's owed sync: `Manual` is the unconditional `sync`
/// (the user pressed Sync now), `Commit` is `sync --if-enabled` (maybe_sync_after_commit rules).
pub fn owed_sync_args(root: &str, kind: crate::job_scheduler::SyncKind) -> Vec<String> {
    let mut args = vec!["sync".to_string(), "--root".to_string(), root.to_string()];
    if kind == crate::job_scheduler::SyncKind::Commit {
        args.push("--if-enabled".to_string());
    }
    args
}

/// The worker printed a `sync_conflict` event as its result (`sync --if-enabled`, a commit's
/// sync after it).
fn is_sync_conflict_event(value: &serde_json::Value) -> bool {
    value.get("type").and_then(|t| t.as_str()) == Some("sync_conflict")
}

/// A plain `sync` or `sync-continue` reports its conflict as a failed report.
fn is_conflict_report(value: &serde_json::Value) -> bool {
    value.get("ok").and_then(|v| v.as_bool()) == Some(false)
        && value.get("action").and_then(|v| v.as_str()) == Some("conflict")
}

/// Whether a worker result reports a sync conflict, in either shape.
pub fn reports_sync_conflict(value: &serde_json::Value) -> bool {
    is_sync_conflict_event(value) || is_conflict_report(value)
}

/// The library root a worker call names with `--root`, if it names one.
pub fn root_arg<'a>(sub_args: &[&'a str]) -> Option<&'a str> {
    let at = sub_args.iter().position(|arg| *arg == "--root")?;
    sub_args.get(at + 1).copied()
}

/// Read a `sync` / `sync --if-enabled` / `sync-continue` result: exit 2 is a conflict, which
/// the worker reports as a `sync_conflict` event or as a report with `action: "conflict"`;
/// any other failure is a warning.
pub fn classify_sync_result(result: Result<serde_json::Value, String>) -> SyncRun {
    use crate::job_scheduler::SyncOutcome;
    let value = match result {
        Ok(value) => value,
        Err(message) => {
            return SyncRun {
                outcome: SyncOutcome::Failed,
                conflict_line: None,
                warning: Some(message),
                done_line: None,
            }
        }
    };
    if is_sync_conflict_event(&value) {
        return SyncRun {
            outcome: SyncOutcome::Conflict,
            conflict_line: Some(value.to_string()),
            warning: None,
            done_line: None,
        };
    }
    if is_conflict_report(&value) {
        let files = value.get("files").cloned().unwrap_or(serde_json::json!([]));
        let names = files
            .as_array()
            .map(|names| {
                names
                    .iter()
                    .filter_map(|n| n.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            })
            .unwrap_or_default();
        let line = serde_json::json!({
            "type": "sync_conflict",
            "files": files,
            "message": format!("Sync conflict in: {names}"),
        })
        .to_string();
        return SyncRun {
            outcome: SyncOutcome::Conflict,
            conflict_line: Some(line),
            warning: None,
            done_line: None,
        };
    }
    let head_changed = value.get("head_changed").and_then(|v| v.as_bool()) == Some(true);
    let done_line = head_changed.then(|| {
        serde_json::json!({
            "type": "sync_done",
            "action": value.get("action").cloned().unwrap_or(serde_json::Value::Null),
            "commit": value.get("commit").cloned().unwrap_or(serde_json::Value::Null),
        })
        .to_string()
    });
    SyncRun {
        outcome: SyncOutcome::Ok,
        conflict_line: None,
        warning: None,
        done_line,
    }
}

#[cfg(feature = "desktop-runtime")]
impl crate::jobs::EventSink for tauri::AppHandle {
    fn send(&self, event: &str, payload: serde_json::Value) {
        use tauri::Emitter;
        let _ = self.emit(event, payload);
    }
}

/// Start what the scheduler let go: launch each released job and run each owed sync, both
/// off the scheduler lock.
#[cfg(feature = "desktop-runtime")]
pub fn advance(app: &tauri::AppHandle, next: crate::jobs::Next) {
    for ticket in next.launch {
        launch_ticket(app.clone(), ticket);
    }
    for (root, kind) in next.syncs {
        spawn_owed_sync(app.clone(), root, kind);
    }
}

/// One owed sync, on its own thread: run it, tell the scheduler how it ended (a conflict
/// keeps the library held), and start whatever that frees.
#[cfg(feature = "desktop-runtime")]
fn spawn_owed_sync(app: tauri::AppHandle, root: String, kind: crate::job_scheduler::SyncKind) {
    use crate::job_scheduler::SyncOutcome;
    use tauri::{Emitter, Manager};
    std::thread::spawn(move || {
        let args = owed_sync_args(&root, kind);
        let refs: Vec<&str> = args.iter().map(String::as_str).collect();
        let run = classify_sync_result(crate::commands::run_worker_json_app(&app, &refs));
        for line in run.conflict_line.iter().chain(run.done_line.iter()) {
            let _ = app.emit(
                "arbor://progress",
                crate::jobs::progress_payload(line, None, &root),
            );
        }
        if run.outcome == SyncOutcome::Failed {
            let message = run.warning.clone().unwrap_or_else(|| "sync failed".to_string());
            let _ = app.emit(
                "arbor://sync-warning",
                serde_json::json!({ "root": root, "message": message }),
            );
        }
        let next = app.state::<crate::jobs::JobHub>().sync_done(&root, run.outcome, &app);
        advance(&app, next);
    });
}

/// How the UI hears about one job's worker lines, and how the job ends. The one place a
/// started job finishes: its row, the scheduler slot, `arbor://job-finished`. A job that
/// never reaches `finish` (a panic, an early return) is ended as failed when this drops,
/// so no slot leaks and the UI never waits on a job that is gone.
#[cfg(feature = "desktop-runtime")]
struct RunningJob {
    app: tauri::AppHandle,
    ticket: crate::job_scheduler::JobTicket,
    finished: bool,
}

#[cfg(feature = "desktop-runtime")]
impl RunningJob {
    fn new(app: tauri::AppHandle, ticket: crate::job_scheduler::JobTicket) -> Self {
        Self {
            app,
            ticket,
            finished: false,
        }
    }

    fn root(&self) -> &str {
        self.ticket.scope.root()
    }

    /// Record one worker line in the job's log and tell the UI.
    fn line(&self, line: &str) {
        use tauri::Emitter;
        let _ = crate::jobs::append_event(Path::new(self.root()), &self.ticket.id, line);
        let _ = self.app.emit(
            "arbor://progress",
            crate::jobs::progress_payload(line, Some(&self.ticket.id), self.root()),
        );
    }

    /// Log a line without telling the UI yet (the exit line waits for the finished row).
    fn record(&self, line: &str) {
        let _ = crate::jobs::append_event(Path::new(self.root()), &self.ticket.id, line);
    }

    fn finish(
        mut self,
        status: crate::jobs::JobStatus,
        exit_code: i32,
        summary: Option<String>,
        exit_line: Option<String>,
    ) {
        self.complete(status, exit_code, summary, exit_line);
    }

    fn complete(
        &mut self,
        status: crate::jobs::JobStatus,
        exit_code: i32,
        summary: Option<String>,
        exit_line: Option<String>,
    ) {
        use tauri::Manager;
        if self.finished {
            return;
        }
        self.finished = true;
        let id = self.ticket.id.clone();
        let _ = std::fs::remove_file(cancel_file_path(&id));
        let _ = std::fs::remove_file(plan_file_path(&id));
        let next = self.app.state::<crate::jobs::JobHub>().complete_job(
            &self.ticket,
            status,
            exit_code,
            summary.as_deref(),
            exit_line.as_deref(),
            &self.app,
        );
        notify_terminal(
            &self.app,
            crate::jobs::operation_for(self.ticket.kind),
            status,
            summary.as_deref(),
        );
        advance(&self.app, next);
    }
}

#[cfg(feature = "desktop-runtime")]
impl Drop for RunningJob {
    fn drop(&mut self) {
        if !self.finished {
            self.complete(
                crate::jobs::JobStatus::Failed,
                -1,
                Some("the job ended unexpectedly".to_string()),
                None,
            );
        }
    }
}

/// What the worker's lines say about how the job ended, tracked as they stream by.
#[cfg(feature = "desktop-runtime")]
#[derive(Default)]
struct TerminalTracker {
    status: Option<crate::jobs::JobStatus>,
    summary: Option<String>,
    skill_failure: Option<String>,
}

#[cfg(feature = "desktop-runtime")]
impl TerminalTracker {
    fn see(&mut self, line: &str, provider_label: &str, provider_id: Option<&str>) {
        use crate::jobs::JobStatus;
        let Ok(value) = serde_json::from_str::<serde_json::Value>(line) else {
            return;
        };
        if let Some(summary) = crate::jobs::skill_failure_summary(&value) {
            self.skill_failure = Some(summary);
        }
        match value.get("type").and_then(|t| t.as_str()) {
            Some("cancelled") => self.status = Some(JobStatus::Cancelled),
            Some("auth_failed") => {
                self.status = Some(JobStatus::Failed);
                self.summary = value
                    .get("reason")
                    .and_then(|r| r.as_str())
                    .map(str::to_string)
                    .or_else(|| Some(format!("{provider_label} is not authenticated")));
                if let Some(id) = provider_id {
                    crate::auth_cache::invalidate_auth(id);
                }
            }
            Some("error") => {
                self.status = Some(JobStatus::Failed);
                self.summary = value
                    .get("message")
                    .and_then(|m| m.as_str())
                    .map(str::to_string);
            }
            _ => {}
        }
    }

    /// The job's final status and summary once the worker has exited.
    fn resolve(
        self,
        terminal_line: &str,
        exit_code: i32,
        provider_label: &str,
        commit_error: Option<String>,
    ) -> (crate::jobs::JobStatus, Option<String>) {
        use crate::jobs::JobStatus;
        let (status, summary) = match self.status {
            Some(status) => (status, self.summary),
            None => crate::jobs::prefer_skill_failure(
                crate::jobs::resolve_terminal_status(terminal_line, exit_code, provider_label),
                exit_code,
                self.skill_failure,
            ),
        };
        match commit_error {
            // The digests are on disk but not in git: the job cannot report success.
            Some(error) if status != JobStatus::Failed => (JobStatus::Failed, Some(error)),
            _ => (status, summary),
        }
    }
}

/// Start a job the scheduler released: take its launch payload, mark the row running, tell
/// the UI, and run it on its own thread. Every path ends the job exactly once.
#[cfg(feature = "desktop-runtime")]
pub fn launch_ticket(app: tauri::AppHandle, ticket: crate::job_scheduler::JobTicket) {
    // The launch waits for the library's git.lock (council C1), which a sync elsewhere may
    // hold for as long as a fetch takes. Run it on the job's own thread so that wait never
    // blocks the caller: `advance` launching other libraries' jobs and their owed syncs, or a
    // Tauri command (council C3).
    std::thread::spawn(move || launch_ticket_now(app, ticket));
}

#[cfg(feature = "desktop-runtime")]
fn launch_ticket_now(app: tauri::AppHandle, ticket: crate::job_scheduler::JobTicket) {
    use crate::job_scheduler::LaunchSpec;
    use tauri::{Emitter, Manager};

    let hub = app.state::<crate::jobs::JobHub>();
    let running = RunningJob::new(app.clone(), ticket.clone());
    let Some(spec) = hub.take_spec(&ticket.id) else {
        running.finish(
            crate::jobs::JobStatus::Failed,
            -1,
            Some("the job's launch details were lost".to_string()),
            None,
        );
        return;
    };
    // The hub wrote this library's jobs-running marker when it admitted the job. A UI
    // committer's sync that began before that marker still holds git.lock and would rebase
    // under the job, so wait for it to finish (council C1); a committer that comes later sees
    // the marker and defers. The lock is not kept across the job.
    // Polled so a Cancel pressed during the wait ends the job here: no worker exists yet to
    // read the cancel file (council r2).
    let cancel_file = cancel_file_path(&ticket.id);
    if !crate::jobs::wait_for_repo_lock_unless(Path::new(running.root()), || cancel_file.exists()) {
        running.finish(
            crate::jobs::JobStatus::Cancelled,
            -1,
            Some("Cancelled before it started".to_string()),
            None,
        );
        return;
    }
    let _ = crate::jobs::mark_started(Path::new(running.root()), &ticket.id);
    let _ = app.emit(
        "arbor://job-started",
        crate::jobs::job_started_payload(&ticket, spec.course()),
    );
    let app_dir = crate::commands::repo_dir(&app);
    match spec {
        LaunchSpec::Update {
            root,
            model,
            provider,
            selections,
            courses,
            trigger,
            transport,
        } => run_update_job(
            running, app_dir, root, model, provider, selections, courses, trigger, transport,
        ),
        LaunchSpec::Study {
            root,
            course,
            skill,
            force,
            thorough,
            digests,
            remote_full,
            model,
            provider,
            from_text_file,
            transport,
        } => run_study_job(
            running,
            app_dir,
            root,
            course,
            skill,
            force,
            thorough,
            digests,
            remote_full,
            model,
            provider,
            from_text_file,
            transport,
        ),
    }
}

/// The plan an Update job's worker reads. A manual job keeps the files the user picked; a
/// folder-watch job plans its files when it starts, so it takes every pending source of its
/// class (empty selections with `courses`, Q15). A job for an SSH worker also carries a
/// top-level `"remote": true`, so the worker doesn't hold back a `different` file there; a local
/// job has no `remote` key (D23, Q188, Q216).
pub fn update_plan_json(
    selections: &[crate::job_scheduler::Selection],
    courses: &[String],
    plan_at_start: bool,
    transport: &WorkerTransport,
) -> String {
    let selections: &[crate::job_scheduler::Selection] =
        if plan_at_start { &[] } else { selections };
    let mut plan = serde_json::json!({ "selections": selections, "courses": courses });
    if matches!(transport, WorkerTransport::Ssh { .. }) {
        plan["remote"] = serde_json::Value::Bool(true);
    }
    plan.to_string()
}

#[cfg(feature = "desktop-runtime")]
fn app_data_dir_of(app: &tauri::AppHandle) -> Result<PathBuf, String> {
    use tauri::Manager;
    app.path().app_data_dir().map_err(|e| e.to_string())
}

#[cfg(feature = "desktop-runtime")]
fn provider_env(app: &tauri::AppHandle, provider_id: &str) -> Vec<(String, String)> {
    let settings = crate::settings::load(app);
    let store = crate::secrets::OsSecretStore;
    crate::secrets::worker_env_for_provider_id(
        effective_provider_id(provider_id),
        &store,
        &settings,
    )
}

#[cfg(feature = "desktop-runtime")]
fn run_update_job(
    running: RunningJob,
    app_dir: PathBuf,
    root: String,
    model: String,
    provider: String,
    selections: Vec<crate::job_scheduler::Selection>,
    courses: Vec<String>,
    trigger: crate::jobs::JobTrigger,
    transport: WorkerTransport,
) {
    let job_id = running.ticket.id.clone();
    let remote = matches!(transport, WorkerTransport::Ssh { .. });
    // A folder-watch job on this computer plans when it starts; a remote one needs its files
    // named to know which classes to upload.
    let plan_json = update_plan_json(
        &selections,
        &courses,
        trigger == crate::jobs::JobTrigger::Watch && !remote,
        &transport,
    );
    let cancel = cancel_file_path(&job_id);
    let plan_path = plan_file_path(&job_id);
    if let Err(error) = std::fs::write(&plan_path, plan_json.as_bytes()) {
        running.finish(
            crate::jobs::JobStatus::Failed,
            -1,
            Some(format!("could not write the update plan: {error}")),
            None,
        );
        return;
    }
    let sub_args = update_sub_args(
        &root,
        &model,
        &provider,
        &cancel.to_string_lossy(),
        &plan_path.to_string_lossy(),
    );
    let message = format!("digest: {}", courses.join(", "));
    let label = crate::settings::provider_label(effective_provider_id(&provider));
    match transport {
        WorkerTransport::Local => {
            let env_pairs = provider_env(&running.app, &provider);
            spawn_local_job(
                running,
                app_dir,
                sub_args,
                env_pairs,
                label,
                effective_provider_id(&provider).to_string(),
                message,
                None,
            );
        }
        WorkerTransport::Ssh { .. } => {
            let app_data = match app_data_dir_of(&running.app) {
                Ok(dir) => dir,
                Err(error) => {
                    running.finish(crate::jobs::JobStatus::Failed, -1, Some(error), None);
                    return;
                }
            };
            let spec = RemoteJobSpec::update(courses, sub_args, plan_path, message);
            spawn_remote_job(running, app_dir, app_data, provider, transport, spec, None);
        }
    }
}

#[cfg(feature = "desktop-runtime")]
fn run_study_job(
    running: RunningJob,
    app_dir: PathBuf,
    root: String,
    course: String,
    skill: String,
    force: bool,
    thorough: bool,
    digests: Vec<String>,
    remote_full: bool,
    model: String,
    provider: String,
    from_text_file: Option<crate::job_scheduler::RemoveOnDrop>,
    transport: WorkerTransport,
) {
    let job_id = running.ticket.id.clone();
    let cancel = cancel_file_path(&job_id);
    let from_text_arg = from_text_file
        .as_ref()
        .map(|file| file.0.to_string_lossy().into_owned());
    let digest_list = (!digests.is_empty()).then_some(digests);
    let model = (!model.trim().is_empty()).then_some(model);
    let label = crate::settings::provider_label(effective_provider_id(&provider));
    let message = if from_text_arg.is_some() {
        format!("study: {course} {skill} from chat")
    } else {
        format!("study: {course} {skill}")
    };
    match transport {
        WorkerTransport::Local => {
            let sub_args = generate_sub_args(
                &root,
                &course,
                &skill,
                force,
                thorough,
                model,
                &provider,
                digest_list.as_deref(),
                false,
                from_text_arg.as_deref(),
                Some(&cancel.to_string_lossy()),
            );
            let env_pairs = provider_env(&running.app, &provider);
            spawn_local_job(
                running,
                app_dir,
                sub_args,
                env_pairs,
                label,
                effective_provider_id(&provider).to_string(),
                message,
                from_text_file,
            );
        }
        WorkerTransport::Ssh { .. } => {
            let app_data = match app_data_dir_of(&running.app) {
                Ok(dir) => dir,
                Err(error) => {
                    running.finish(crate::jobs::JobStatus::Failed, -1, Some(error), None);
                    return;
                }
            };
            let sub_args = generate_sub_args(
                &root,
                &course,
                &skill,
                force,
                thorough,
                model,
                &provider,
                digest_list.as_deref(),
                remote_full,
                from_text_arg.as_deref(),
                None,
            );
            let spec = RemoteJobSpec::generate(
                &course,
                &skill,
                sub_args,
                from_text_file.as_ref().map(|file| file.0.clone()),
            );
            spawn_remote_job(
                running,
                app_dir,
                app_data,
                provider,
                transport,
                spec,
                from_text_file,
            );
        }
    }
}

/// A local worker for one job, on its own thread. The worker never commits or syncs: Rust
/// runs `commit-written --no-sync` for what it wrote (whatever its exit code), and the
/// library syncs once when its last job ends.
#[cfg(feature = "desktop-runtime")]
fn spawn_local_job(
    running: RunningJob,
    app_dir: PathBuf,
    sub_args: Vec<String>,
    env_pairs: Vec<(String, String)>,
    provider_label: String,
    provider_id: String,
    commit_message: String,
    from_text_guard: Option<crate::job_scheduler::RemoveOnDrop>,
) {
    use tauri::Manager;
    let sub_arg_refs: Vec<&str> = sub_args.iter().map(String::as_str).collect();
    let sidecar = packaged_sidecar();
    let argv = resolve_worker_argv(
        &|k| std::env::var(k).ok(),
        &default_python_dir(&app_dir),
        &sub_arg_refs,
        sidecar.as_deref(),
    );
    std::thread::spawn(move || {
        let _from_text = from_text_guard;
        let root = running.root().to_string();
        let job_id = running.ticket.id.clone();
        let env_refs: Vec<(&str, &str)> = env_pairs
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        let mut tracker = TerminalTracker::default();
        let outcome = run_job_process(
            &argv,
            &env_refs,
            |line| {
                tracker.see(line, &provider_label, Some(&provider_id));
                running.line(line);
            },
            |paths| {
                run_local_commit_written(
                    &app_dir,
                    Path::new(&root),
                    &job_id,
                    &root,
                    paths,
                    &commit_message,
                    true,
                    &running.app,
                )?;
                running.app.state::<crate::jobs::JobHub>().note_commit(&root);
                Ok(())
            },
        );
        let code = outcome.exit_code;
        let exit_line = format!("{{\"type\":\"worker_exit\",\"code\":{code}}}");
        running.record(&exit_line);
        let (status, summary) = tracker.resolve(
            &outcome.terminal_line,
            code,
            &provider_label,
            outcome.commit_error,
        );
        crate::auth_cache::invalidate_if_auth_failure(summary.as_deref(), &provider_id);
        running.finish(status, code, summary, Some(exit_line));
    });
}

#[cfg(feature = "desktop-runtime")]
pub fn run_remote_worker_lines(
    app_data_dir: &Path,
    transport: &WorkerTransport,
    request_tokens: &[String],
    on_line: &mut dyn FnMut(&str),
) -> Result<(), String> {
    use crate::remote_job::RemoteOps;
    let endpoint = validate_ssh(transport)?;
    let mut ops = crate::remote_job::SystemRemoteOps::new(endpoint.clone(), app_data_dir, None)?;
    let mut tokens = endpoint.worker_tokens;
    tokens.extend_from_slice(request_tokens);
    match ops.run(&tokens, on_line, None) {
        Ok(0) => Ok(()),
        Ok(code) => Err(map_ssh_error("", code)),
        Err(stderr) => Err(map_ssh_error(&stderr, 255)),
    }
}

#[cfg(feature = "desktop-runtime")]
pub fn run_remote_check_auth(
    app: &tauri::AppHandle,
    transport: &WorkerTransport,
    provider_id: &str,
) -> Result<serde_json::Value, String> {
    use tauri::Manager;
    let app_data = app.path().app_data_dir().map_err(|e| e.to_string())?;
    let mut stdout = String::new();
    run_remote_worker_lines(
        &app_data,
        transport,
        &[
            "check-auth".to_string(),
            "--provider".to_string(),
            effective_provider_id(provider_id).to_string(),
        ],
        &mut |line| stdout = line.to_string(),
    )?;
    parse_worker_json_output(&stdout, "", None)
}

/// Commit what a job wrote: `commit-written --no-sync`. Jobs never sync in-process; the
/// library syncs once when its last job ends. Its output lines join the job's log.
#[cfg(feature = "desktop-runtime")]
fn run_local_commit_written(
    app_dir: &Path,
    knowledge_root: &Path,
    job_id: &str,
    root: &str,
    paths: &[String],
    message: &str,
    index: bool,
    app: &tauri::AppHandle,
) -> Result<(), String> {
    use crate::jobs;
    use tauri::Emitter;

    let sub_args = commit_written_args(root, message, index, paths);
    let sub_refs: Vec<&str> = sub_args.iter().map(String::as_str).collect();
    let sidecar = packaged_sidecar();
    let argv = resolve_worker_argv(
        &|k| std::env::var(k).ok(),
        &default_python_dir(app_dir),
        &sub_refs,
        sidecar.as_deref(),
    );
    if let Some(err) = uv_project_missing_error(&argv) {
        return Err(err);
    }
    let mut command = worker_command(&argv[0]);
    let output = command
        .args(&argv[1..])
        .env("PATH", process_path())
        .output()
        .map_err(|e| format!("commit-written failed: {e}"))?;
    for line in String::from_utf8_lossy(&output.stdout).lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let _ = jobs::append_event(knowledge_root, job_id, line);
        let _ = app.emit(
            "arbor://progress",
            jobs::progress_payload(line, Some(job_id), root),
        );
    }
    if output.status.success() {
        Ok(())
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        if stderr.is_empty() {
            Err(format!(
                "commit-written exited with {}",
                output.status.code().unwrap_or(-1)
            ))
        } else {
            Err(stderr)
        }
    }
}

/// The worker call that commits a job's paths without syncing.
pub fn commit_written_args(root: &str, message: &str, index: bool, paths: &[String]) -> Vec<String> {
    let mut sub_args = vec![
        "commit-written".to_string(),
        "--root".to_string(),
        root.to_string(),
        "--message".to_string(),
        message.to_string(),
        "--no-sync".to_string(),
    ];
    if index {
        sub_args.push("--index".to_string());
    }
    sub_args.push("--".to_string());
    sub_args.extend(paths.iter().cloned());
    sub_args
}

/// What a remote job runs; built by pure constructors so tests can check it.
#[derive(Debug, Clone)]
pub(crate) struct RemoteJobSpec {
    courses: Vec<String>,
    remote_tokens: Vec<String>,
    plan_file: Option<PathBuf>,
    from_text_file: Option<PathBuf>,
    message: String,
    /// Run `commit-written --index` locally once the remote files are synced down.
    index: bool,
}

#[cfg_attr(not(feature = "desktop-runtime"), allow(dead_code))]
impl RemoteJobSpec {
    pub(crate) fn update(
        courses: Vec<String>,
        remote_tokens: Vec<String>,
        plan_file: PathBuf,
        message: String,
    ) -> Self {
        Self {
            courses,
            remote_tokens,
            plan_file: Some(plan_file),
            from_text_file: None,
            message,
            index: true,
        }
    }

    pub(crate) fn generate(
        course: &str,
        skill: &str,
        remote_tokens: Vec<String>,
        from_text_file: Option<PathBuf>,
    ) -> Self {
        Self {
            courses: vec![course.to_string()],
            remote_tokens,
            plan_file: None,
            from_text_file,
            message: format!("study: {course} {skill}"),
            index: true,
        }
    }

    pub(crate) fn into_request(
        self,
        endpoint: ValidatedSsh,
        local_root: PathBuf,
    ) -> crate::remote_job::RemoteJobRequest {
        crate::remote_job::RemoteJobRequest {
            endpoint,
            local_root,
            courses: self.courses,
            remote_tokens: self.remote_tokens,
            plan_file: self.plan_file,
            from_text_file: self.from_text_file,
            message: self.message,
            index: self.index,
            cancel_after_first_line: false,
        }
    }
}

/// A remote (SSH) worker for one job, on its own thread: upload the class, run the worker with
/// `--no-commit`, bring back what it wrote, commit it locally (even after a failed run).
#[cfg(feature = "desktop-runtime")]
fn spawn_remote_job(
    running: RunningJob,
    app_dir: PathBuf,
    app_data_dir: PathBuf,
    provider_id: String,
    transport: WorkerTransport,
    spec: RemoteJobSpec,
    from_text_file: Option<crate::job_scheduler::RemoveOnDrop>,
) {
    use crate::auth_cache;
    use crate::jobs::JobStatus;
    use crate::remote_job::{run_remote_job, SystemRemoteOps};
    use tauri::Manager;

    let auth_cache_key = auth_cache::auth_cache_key(&transport, &effective_provider_id(&provider_id).to_string());
    std::thread::spawn(move || {
        let _from_text = from_text_file;
        let root = running.root().to_string();
        let job_id = running.ticket.id.clone();
        let knowledge_root = PathBuf::from(&root);
        let endpoint = match validate_ssh(&transport) {
            Ok(e) => e,
            Err(e) => {
                running.finish(JobStatus::Failed, -1, Some(e), None);
                return;
            }
        };
        let mut ops = match SystemRemoteOps::new(endpoint.clone(), &app_data_dir, Some(&job_id)) {
            Ok(o) => o,
            Err(e) => {
                running.finish(JobStatus::Failed, -1, Some(e), None);
                return;
            }
        };
        // A cancel that landed before the cancel handle existed left its file behind.
        if cancel_file_path(&job_id).is_file() {
            let _ = crate::remote_job::RemoteOps::kill(&mut ops);
        }
        let req = spec.into_request(endpoint, knowledge_root.clone());
        let auth_key = auth_cache_key.clone();
        let mut emit_line = |line: &str| {
            if let Ok(value) = serde_json::from_str::<serde_json::Value>(line) {
                if value.get("type").and_then(|t| t.as_str()) == Some("auth_failed") {
                    auth_cache::invalidate_auth_cache_key(&auth_key);
                }
            }
            running.line(line);
        };
        let outcome = run_remote_job(
            &mut ops,
            &req,
            &mut |paths, msg, idx| {
                run_local_commit_written(
                    &app_dir,
                    &knowledge_root,
                    &job_id,
                    &root,
                    paths,
                    msg,
                    idx,
                    &running.app,
                )?;
                running.app.state::<crate::jobs::JobHub>().note_commit(&root);
                Ok(())
            },
            Some(&mut emit_line),
        );

        let (status, summary) = if outcome.killed && outcome.error.is_none() {
            (JobStatus::Cancelled, None)
        } else if let Some(err) = outcome.error {
            (JobStatus::Failed, Some(err))
        } else {
            (JobStatus::Succeeded, None)
        };
        let code = if status == JobStatus::Failed { -1 } else { 0 };
        auth_cache::invalidate_if_auth_failure_for_key(summary.as_deref(), &auth_cache_key);
        drop(ops);
        running.finish(status, code, summary, None);
    });
}

#[cfg(feature = "desktop-runtime")]
fn notify_terminal(
    app: &tauri::AppHandle,
    operation: &str,
    status: crate::jobs::JobStatus,
    summary: Option<&str>,
) {
    use tauri_plugin_notification::NotificationExt;
    let title = match status {
        crate::jobs::JobStatus::Succeeded => format!("Arbor {operation} finished"),
        crate::jobs::JobStatus::Cancelled => format!("Arbor {operation} cancelled"),
        crate::jobs::JobStatus::Failed => format!("Arbor {operation} failed"),
        _ => format!("Arbor {operation}"),
    };
    let body = summary.unwrap_or(status.as_str());
    let _ = app.notification().builder().title(title).body(body).show();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn no_env(_: &str) -> Option<String> {
        None
    }

    #[test]
    fn scrub_agent_env_removes_each_agent_variable() {
        let mut command = Command::new("true");
        scrub_agent_env(&mut command);
        let envs: Vec<_> = command.get_envs().collect();
        for key in AGENT_ENV_VARS {
            assert!(
                envs.iter().any(|(k, v)| *k == std::ffi::OsStr::new(key) && v.is_none()),
                "{key} not scrubbed"
            );
        }
        assert_eq!(
            AGENT_ENV_VARS,
            [
                "CLAUDECODE",
                "CLAUDE_CODE_ENTRYPOINT",
                "CLAUDE_CODE_SSE_PORT",
                "CLAUDE_CODE_SESSION_ID",
                "CLAUDE_CODE_CHILD_NOTES_DIR",
                "CLAUDE_CODE_MESSAGING_SOCKET",
                "CLAUDE_CODE_MESSAGING_TOKEN",
                "CLAUDE_CODE_CHILD_SESSION",
                "CLAUDE_CODE_SESSION_ATTENDED",
                "CLAUDE_CODE_EXECPATH",
                "CLAUDE_EFFORT",
                "CLAUDE_PID",
                "CLAUDE_AGENT_SDK_VERSION",
                "AI_AGENT",
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn scrub_agent_env_hides_claudecode_from_the_child() {
        let mut command = Command::new("sh");
        command
            .arg("-c")
            .arg("echo ${CLAUDECODE-unset}:${CLAUDE_CODE_ENTRYPOINT-unset}:${CLAUDE_CODE_SSE_PORT-unset}")
            .env("CLAUDECODE", "1")
            .env("CLAUDE_CODE_ENTRYPOINT", "cli")
            .env("CLAUDE_CODE_SSE_PORT", "1234");
        scrub_agent_env(&mut command);
        let output = command.output().unwrap();
        assert_eq!(
            String::from_utf8_lossy(&output.stdout).trim(),
            "unset:unset:unset"
        );
    }

    /// Source with every `#[cfg(test)] mod … { … }` block cut out (brace-matched),
    /// so production code after a tests module is still checked.
    fn without_test_modules(source: &str) -> String {
        let mut out = String::new();
        let mut rest = source;
        while let Some(start) = rest.find("#[cfg(test)]\nmod ") {
            out.push_str(&rest[..start]);
            let body = &rest[start..];
            let open = body.find('{').expect("test module opens");
            let mut depth = 0usize;
            let mut end = body.len();
            for (i, c) in body[open..].char_indices() {
                match c {
                    '{' => depth += 1,
                    '}' => {
                        depth -= 1;
                        if depth == 0 {
                            end = open + i + 1;
                            break;
                        }
                    }
                    _ => {}
                }
            }
            rest = &body[end..];
        }
        out.push_str(rest);
        out
    }

    #[test]
    fn every_worker_spawn_goes_through_worker_command() {
        // A Command that launches the Python worker is built from its argv; it must
        // come from `worker_command`, which scrubs the agent env vars (Q9).
        for (file, source, allowed) in [
            ("worker.rs", include_str!("worker.rs"), 0),
            ("worker_pool.rs", include_str!("worker_pool.rs"), 0),
            ("commands.rs", include_str!("commands.rs"), 0),
        ] {
            let production = without_test_modules(source);
            let raw = production.matches("Command::new(&argv[0])").count();
            assert_eq!(raw, allowed, "{file}: worker spawn not built with worker_command");
        }
        let builder = without_test_modules(include_str!("worker.rs"));
        assert!(builder.contains("let mut command = Command::new(program);\n    scrub_agent_env(&mut command);"));
    }

    #[test]
    fn launch_ticket_runs_the_lock_wait_off_the_callers_thread() {
        // council C3: `advance` launches tickets one by one before it spawns owed syncs, and
        // start_update launches from a Tauri command. The git.lock wait must never run on
        // those threads, or one library's sync stalls every other library.
        let production = without_test_modules(include_str!("worker.rs"));
        let start = production.find("pub fn launch_ticket(").expect("launch_ticket exists");
        let rest = &production[start..];
        let body = &rest[..rest.find("\n\u{7d}\n").expect("launch_ticket ends")];
        assert!(
            body.contains("std::thread::spawn(move || launch_ticket_now(app, ticket))"),
            "{body}"
        );
        assert!(!body.contains("wait_for_repo_lock"), "{body}");
        // ...and the wait itself gives up when the job's cancel file appears.
        let now = production.find("fn launch_ticket_now(").expect("launch_ticket_now exists");
        let rest = &production[now..];
        let body = &rest[..rest.find("\n\u{7d}\n").expect("launch_ticket_now ends")];
        assert!(body.contains("|| cancel_file.exists()"), "{body}");
        assert!(body.contains("JobStatus::Cancelled"), "{body}");
    }

    #[test]
    fn launch_ticket_waits_out_a_running_sync_before_it_starts_the_job() {
        // launch_ticket needs a running app, so check its order in the source: the hub has
        // written jobs-running by the time it runs, and the worker may only start after the
        // library's git.lock has been taken and let go once (council C1; the lock itself is
        // proved in jobs.rs `launch_waits_for_a_sync_that_holds_the_repo_lock_…`).
        let production = without_test_modules(include_str!("worker.rs"));
        let start = production
            .find("fn launch_ticket_now(")
            .expect("launch_ticket_now exists");
        let rest = &production[start..];
        let body = &rest[..rest.find("\n}\n").expect("launch_ticket ends")];
        let take = body.find("hub.take_spec(").expect("takes the launch details");
        let wait = body
            .find("crate::jobs::wait_for_repo_lock_unless(")
            .expect("launch_ticket waits for the repo lock");
        let started = body.find("mark_started(").expect("marks the row started");
        let run = body.find("run_update_job(").expect("runs the job");
        assert!(take < wait && wait < started && started < run, "{body}");
    }

    #[test]
    fn without_test_modules_keeps_code_after_the_tests_block() {
        let src = "fn a() {}\n#[cfg(test)]\nmod tests {\n    fn t() { if x { y } }\n}\nfn b() { Command::new(&argv[0]); }\n";
        let kept = without_test_modules(src);
        assert!(kept.contains("fn a()") && kept.contains("fn b()") && !kept.contains("fn t()"));
    }

    #[test]
    fn default_uses_uv_run() {
        let argv = resolve_worker_argv(&no_env, "/repo/python", &["check-auth"], None);
        assert_eq!(
            argv,
            vec![
                "uv",
                "run",
                "--project",
                "/repo/python",
                "arbor-worker",
                "check-auth"
            ]
        );
    }

    #[test]
    fn env_override_splits_and_appends() {
        let env = |k: &str| {
            if k == "ARBOR_WORKER_CMD" {
                Some("arbor-worker".to_string())
            } else {
                None
            }
        };
        let argv = resolve_worker_argv(&env, "/repo/python", &["update", "--root", "/k"], None);
        assert_eq!(argv, vec!["arbor-worker", "update", "--root", "/k"]);
    }

    #[test]
    fn python_dir_env_override() {
        let env = |k: &str| {
            if k == "ARBOR_PYTHON_DIR" {
                Some("/custom/py".to_string())
            } else {
                None
            }
        };
        let argv = resolve_worker_argv(&env, "/repo/python", &["list-models"], None);
        assert_eq!(argv[3], "/custom/py");
    }

    #[test]
    fn sidecar_path_used_when_file_exists() {
        let path = std::env::temp_dir().join("arbor-worker-sidecar-test");
        std::fs::write(&path, b"x").unwrap();
        let argv = resolve_worker_argv(&no_env, "/repo/python", &["check-auth"], Some(&path));
        assert_eq!(argv[0], path.to_string_lossy());
        assert_eq!(argv[1], "check-auth");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn sidecar_wins_over_env_override() {
        let path = std::env::temp_dir().join("arbor-worker-sidecar-wins");
        std::fs::write(&path, b"x").unwrap();
        let env = |k: &str| {
            if k == "ARBOR_WORKER_CMD" {
                Some("arbor-worker".to_string())
            } else {
                None
            }
        };
        let argv = resolve_worker_argv(&env, "/repo/python", &["check-auth"], Some(&path));
        assert_eq!(argv[0], path.to_string_lossy());
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn missing_sidecar_falls_back_to_uv() {
        let missing = PathBuf::from("/no/such/arbor-worker-sidecar");
        let argv = resolve_worker_argv(&no_env, "/repo/python", &["check-auth"], Some(&missing));
        assert_eq!(
            argv,
            vec![
                "uv",
                "run",
                "--project",
                "/repo/python",
                "arbor-worker",
                "check-auth"
            ]
        );
    }

    fn sample_ssh() -> ValidatedSsh {
        ValidatedSsh {
            host: "h".to_string(),
            port: 22,
            user: None,
            identity_file: None,
            worker_tokens: vec!["arbor-worker".to_string()],
            remote_root: "/r".to_string(),
        }
    }

    #[test]
    fn remote_generate_request_indexes_on_commit() {
        let req = RemoteJobSpec::generate(
            "Bio",
            "flashcards",
            vec!["generate".to_string()],
            Some(PathBuf::from("/tmp/from-text.md")),
        )
        .into_request(sample_ssh(), PathBuf::from("/local/knowledge"));
        assert!(req.index);
        assert_eq!(req.courses, vec!["Bio".to_string()]);
        assert_eq!(req.message, "study: Bio flashcards");
        assert_eq!(req.from_text_file, Some(PathBuf::from("/tmp/from-text.md")));
        assert!(req.plan_file.is_none());
    }

    #[test]
    fn remote_update_request_still_indexes_on_commit() {
        let req = RemoteJobSpec::update(
            vec!["Bio".to_string()],
            vec!["update".to_string()],
            PathBuf::from("/tmp/plan.json"),
            "digest: Bio".to_string(),
        )
        .into_request(sample_ssh(), PathBuf::from("/local/knowledge"));
        assert!(req.index);
        assert_eq!(req.plan_file, Some(PathBuf::from("/tmp/plan.json")));
    }

    #[test]
    fn generate_args_use_fake_without_a_model() {
        let args = generate_sub_args(
            "/knowledge",
            "Biology",
            "flashcards",
            false,
            false,
            None,
            "grok",
            None,
            false,
            None,
            None,
        );
        assert!(args.ends_with(&["--provider".into(), "fake".into()]));
        assert!(!args.contains(&"--model".to_string()));
    }

    #[test]
    fn generate_args_use_codex_and_model_when_selected() {
        let args = generate_sub_args(
            "/knowledge",
            "Biology",
            "flashcards",
            true,
            false,
            Some("gpt-5.6-sol".into()),
            "codex",
            None,
            false,
            None,
            None,
        );
        assert!(args.contains(&"--force".to_string()));
        assert!(args.ends_with(&[
            "--provider".into(),
            "codex".into(),
            "--model".into(),
            "gpt-5.6-sol".into(),
        ]));
    }

    #[test]
    fn generate_args_treat_an_empty_model_as_fake() {
        let args = generate_sub_args(
            "/knowledge",
            "Biology",
            "flashcards",
            false,
            false,
            Some("  ".into()),
            "grok",
            None,
            false,
            None,
            None,
        );
        assert!(args.ends_with(&["--provider".into(), "fake".into()]));
    }

    #[test]
    fn generate_args_use_grok_and_model_when_selected() {
        let args = generate_sub_args(
            "/knowledge",
            "Biology",
            "flashcards",
            false,
            false,
            Some("grok-4.7".into()),
            "grok",
            None,
            false,
            None,
            None,
        );
        assert!(args.ends_with(&[
            "--provider".into(),
            "grok".into(),
            "--model".into(),
            "grok-4.7".into(),
        ]));
    }

    #[test]
    fn resolve_study_job_digests_rejects_foreign_course_before_job() {
        let err = resolve_study_job_digests(
            Path::new("/knowledge"),
            "Bio",
            "flashcards",
            Some(vec!["Chem/digests/a.md".to_string()]),
            false,
        )
        .unwrap_err();
        assert!(err.contains("Chem/digests/a.md"));
    }

    #[test]
    fn resolve_study_job_digests_treats_empty_list_as_none() {
        let (resolved, full) = resolve_study_job_digests(
            Path::new("/knowledge"),
            "Bio",
            "flashcards",
            Some(vec![]),
            false,
        )
        .unwrap();
        assert!(resolved.is_none());
        assert!(!full);
    }

    #[test]
    fn generate_args_include_scoped_digests_local() {
        let digests = vec![
            "Bio/digests/a.md".to_string(),
            "Bio/digests/b.md".to_string(),
        ];
        let args = generate_sub_args(
            "/knowledge",
            "Bio",
            "flashcards",
            false,
            false,
            None,
            "grok",
            Some(&digests),
            false,
            None,
            None,
        );
        assert!(args.contains(&"--digests".to_string()));
        assert!(args.contains(&"Bio/digests/a.md,Bio/digests/b.md".to_string()));
        assert!(!args.contains(&"--full".to_string()));
    }

    #[test]
    fn resolve_study_job_digests_ssh_concepts_skips_remote_full() {
        let root = std::env::temp_dir().join(format!(
            "arbor-resolve-concepts-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("Bio").join("digests")).unwrap();
        std::fs::write(root.join("Bio").join("digests").join("a.md"), "# A\n").unwrap();
        let (resolved, full) =
            resolve_study_job_digests(&root, "Bio", "concepts", None, true).unwrap();
        assert!(resolved.is_none());
        assert!(!full);
    }

    #[test]
    fn generate_sub_args_ssh_concepts_omits_digest_flags() {
        let digests = vec!["Bio/digests/a.md".to_string()];
        let args = generate_sub_args(
            "/knowledge",
            "Bio",
            "concepts",
            false,
            false,
            None,
            "grok",
            Some(&digests),
            true,
            None,
            None,
        );
        assert!(!args.contains(&"--digests".to_string()));
        assert!(!args.contains(&"--full".to_string()));
        assert_eq!(
            args,
            vec![
                "generate".to_string(),
                "--root".to_string(),
                "/knowledge".to_string(),
                "--course".to_string(),
                "Bio".to_string(),
                "--skill".to_string(),
                "concepts".to_string(),
                "--no-commit".to_string(),
                "--provider".to_string(),
                "fake".to_string(),
            ]
        );
    }

    #[test]
    fn generate_args_remote_full_includes_every_digest_and_full_flag() {
        let root = std::env::temp_dir().join(format!(
            "arbor-digest-forms-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root.join("Bio").join("digests")).unwrap();
        let digests_dir = root.join("Bio").join("digests");
        std::fs::write(digests_dir.join("a.md"), "# A\n").unwrap();
        std::fs::write(digests_dir.join("b.md"), "# B\n").unwrap();
        let forms = course_digest_forms(&root, "Bio").unwrap();
        assert_eq!(
            forms,
            vec![
                "Bio/digests/a.md".to_string(),
                "Bio/digests/b.md".to_string(),
            ]
        );
        let args = generate_sub_args(
            "/knowledge",
            "Bio",
            "quiz",
            true,
            false,
            None,
            "fake",
            Some(&forms),
            true,
            None,
            None,
        );
        assert!(args.contains(&"--full".to_string()));
        assert!(args.contains(&"Bio/digests/a.md,Bio/digests/b.md".to_string()));
    }

    #[test]
    fn generate_args_carry_thorough_for_flashcards_and_quiz_only() {
        let args = |skill: &str| {
            generate_sub_args(
                "/k", "Bio", skill, true, true, None, "claude", None, false, None, None,
            )
        };
        assert!(args("flashcards").contains(&"--thorough".to_string()));
        assert!(args("quiz").contains(&"--thorough".to_string()));
        assert!(!args("concepts").contains(&"--thorough".to_string()));
        let plain = generate_sub_args(
            "/k", "Bio", "quiz", true, false, None, "claude", None, false, None, None,
        );
        assert!(!plain.contains(&"--thorough".to_string()));
    }

    #[test]
    fn generate_args_include_from_text_file_local() {
        let digests = vec!["Bio/digests/a.md".to_string()];
        let tmp = "/tmp/arbor-from-text-local.txt";
        let args = generate_sub_args(
            "/knowledge",
            "Bio",
            "flashcards",
            false,
            false,
            None,
            "fake",
            Some(&digests),
            false,
            Some(tmp),
            None,
        );
        assert!(args.contains(&"--from-text-file".to_string()));
        assert!(args.contains(&tmp.to_string()));
        assert!(!args.contains(&"--full".to_string()));
    }

    #[test]
    fn resolve_study_from_text_rejects_blank_whitespace() {
        for blank in ["", "   ", "\n\t"] {
            let err = resolve_study_from_text(
                "flashcards",
                &Some(vec!["Bio/digests/a.md".to_string()]),
                Some(blank),
            )
            .unwrap_err();
            assert!(err.contains("empty"), "blank={blank:?} err={err}");
        }
        assert!(resolve_study_from_text("quiz", &None, None).unwrap().is_none());
    }

    #[test]
    fn resolve_study_from_text_counts_untrimmed_length() {
        let pad = " ".repeat(FROM_TEXT_MAX_CHARS);
        let text = format!("{pad}x");
        let err = resolve_study_from_text(
            "flashcards",
            &Some(vec!["Bio/digests/a.md".to_string()]),
            Some(&text),
        )
        .unwrap_err();
        assert!(err.contains("20000"));
    }

    #[test]
    fn write_from_text_temp_uses_private_mode_and_unique_name() {
        let dir = std::env::temp_dir().join(format!(
            "arbor-from-text-test-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let path_a = write_from_text_temp(&dir, "alpha").expect("write a");
        let path_b = write_from_text_temp(&dir, "beta").expect("write b");
        assert_ne!(path_a, path_b);
        let name = path_a
            .file_name()
            .and_then(|s| s.to_str())
            .expect("file name");
        assert!(name.starts_with("arbor-from-text-"));
        assert!(name.contains(&format!("{}", std::process::id())));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path_a)
                .expect("metadata")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        }
        let _ = std::fs::remove_file(path_a);
        let _ = std::fs::remove_file(path_b);
        let _ = std::fs::remove_dir(dir);
    }

    #[test]
    fn resolve_study_from_text_rejects_empty_digests() {
        let err = resolve_study_from_text(
            "flashcards",
            &Some(vec![]),
            Some("answer text"),
        )
        .unwrap_err();
        assert!(err.contains("digest"));
    }

    #[test]
    fn resolve_study_from_text_rejects_long_text_before_job() {
        let long = "x".repeat(FROM_TEXT_MAX_CHARS + 1);
        let err = resolve_study_from_text(
            "quiz",
            &Some(vec!["Bio/digests/a.md".to_string()]),
            Some(&long),
        )
        .unwrap_err();
        assert!(err.contains("20000"));
    }

    #[test]
    fn update_sub_args_includes_grok_provider() {
        let args = update_sub_args("/k", "grok-4.7", "grok", "/cancel", "/plan");
        assert!(args.contains(&"--provider".to_string()));
        assert!(args.contains(&"grok".to_string()));
        assert!(!args.contains(&"codex".to_string()));
        assert!(args.contains(&"--model".to_string()));
        assert!(args.contains(&"grok-4.7".to_string()));
    }

    #[test]
    fn parse_worker_json_uses_the_last_json_line() {
        let value = parse_worker_json_output(
            "warning: downloading\n{\"authenticated\":false,\"reason\":\"not found\"}\nerror: exit 1\n",
            "",
            None,
        )
        .unwrap();
        assert_eq!(value["authenticated"], false);
        assert_eq!(value["reason"], "not found");
    }

    #[test]
    fn parse_worker_json_reports_stderr_when_stdout_is_empty() {
        let err = parse_worker_json_output("", "failed to launch uv", None).unwrap_err();
        assert!(err.contains("failed to launch uv"));
    }

    #[test]
    fn parse_worker_json_startup_failure_includes_exit_and_stderr() {
        let err = parse_worker_json_output("", "Python shared library load failed", Some(255))
            .unwrap_err();
        assert!(err.contains("worker failed to start (exit 255)"));
        assert!(err.contains("Python shared library load failed"));
    }

    #[test]
    fn parse_worker_json_startup_tail_does_not_split_a_char() {
        let stderr = format!("{}{}", "é", "a".repeat(599));
        assert_eq!(stderr.len(), 601);
        assert!(!stderr.is_char_boundary(1));
        let err = parse_worker_json_output("", &stderr, Some(255)).unwrap_err();
        assert!(err.contains("worker failed to start (exit 255)"));
        assert!(err.contains('é') || err.contains('a'));
    }

    #[test]
    fn augmented_path_puts_homebrew_ahead_of_usr_bin() {
        let path = augmented_path_from(Some("/Users/ada"), None, Some("/usr/bin:/bin"));
        let text = path.to_string_lossy();
        let brew = text.find("/opt/homebrew/bin").expect("homebrew");
        let usr = text.find("/usr/bin").expect("usr");
        assert!(brew < usr);
        assert!(text.contains("/Users/ada/.local/bin"));
    }

    #[test]
    fn augmented_path_prefers_login_shell_and_dedupes() {
        let path = augmented_path_from(
            Some("/Users/ada"),
            Some("/custom/bin:/opt/homebrew/bin"),
            Some("/usr/bin:/custom/bin"),
        );
        let binding = path.to_string_lossy();
        let parts: Vec<&str> = binding.split(':').collect();
        assert_eq!(parts[0], "/custom/bin");
        assert_eq!(parts.iter().filter(|p| **p == "/custom/bin").count(), 1);
        let brew = parts.iter().position(|p| *p == "/opt/homebrew/bin").unwrap();
        let usr = parts.iter().position(|p| *p == "/usr/bin").unwrap();
        assert!(brew < usr);
    }

    #[test]
    fn augmented_path_handles_empty_optional_inputs() {
        let path = augmented_path_from(None, None, None);
        let text = path.to_string_lossy();
        assert!(text.contains("/opt/homebrew/bin"));
        assert!(text.contains("/usr/local/bin"));
    }

    #[test]
    fn extract_login_shell_path_parses_markers() {
        assert_eq!(
            extract_login_shell_path("noise __ARBOR_PATH__/a:/b__ARBOR_PATH__ tail"),
            Some("/a:/b".to_string())
        );
        assert_eq!(extract_login_shell_path("__ARBOR_PATH____ARBOR_PATH__"), None);
    }

    #[test]
    fn sidecar_candidates_prefers_onedir_layout() {
        let root = unique_dir("arbor-sidecar-layout");
        let macos = root.join("Contents/MacOS");
        let resources = root.join("Contents/Resources/arbor-worker");
        std::fs::create_dir_all(&macos).unwrap();
        std::fs::create_dir_all(&resources).unwrap();
        let onedir_worker = resources.join("arbor-worker");
        std::fs::write(&onedir_worker, b"x").unwrap();
        let onefile = macos.join("arbor-worker-x86_64-apple-darwin");
        std::fs::write(&onefile, b"y").unwrap();

        let candidates = sidecar_candidates(macos.as_path());
        assert_eq!(
            first_existing_sidecar(&candidates),
            Some(onedir_worker.canonicalize().unwrap())
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn sidecar_candidates_falls_back_to_onefile_in_exe_dir() {
        let dir = unique_dir("arbor-sidecar-onefile");
        let triple = dir.join("arbor-worker-aarch64-unknown-linux-gnu");
        std::fs::write(&triple, b"x").unwrap();
        let candidates = sidecar_candidates(dir.as_path());
        assert_eq!(
            first_existing_sidecar(&candidates),
            Some(triple.canonicalize().unwrap())
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sidecar_candidates_linux_onedir_next_to_exe() {
        let dir = unique_dir("arbor-sidecar-linux-onedir");
        let nested = dir.join("arbor-worker");
        std::fs::create_dir_all(&nested).unwrap();
        let worker = nested.join("arbor-worker");
        std::fs::write(&worker, b"x").unwrap();
        let candidates = sidecar_candidates(dir.as_path());
        assert_eq!(
            first_existing_sidecar(&candidates),
            Some(worker.canonicalize().unwrap())
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sidecar_in_dir_finds_triple_suffixed_binary() {
        let dir = std::env::temp_dir().join(format!(
            "arbor-sidecar-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let triple = dir.join("arbor-worker-aarch64-apple-darwin");
        std::fs::write(&triple, b"x").unwrap();
        assert_eq!(sidecar_path_in(&dir).as_deref(), Some(triple.as_path()));
        let plain = dir.join("arbor-worker");
        std::fs::write(&plain, b"x").unwrap();
        assert_eq!(sidecar_path_in(&dir).as_deref(), Some(plain.as_path()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn unique_dir(prefix: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "{prefix}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn fake_arbor_layout() -> PathBuf {
        let repo = unique_dir("arbor-repo");
        std::fs::create_dir_all(repo.join("python")).unwrap();
        std::fs::write(
            repo.join("python/pyproject.toml"),
            "[project]\nname = \"arbor-worker\"\n",
        )
        .unwrap();
        std::fs::create_dir_all(repo.join("desktop/src-tauri/target/debug")).unwrap();
        repo
    }

    #[test]
    fn tauri_dev_does_not_resolve_python_under_target() {
        let repo = fake_arbor_layout();
        let src_tauri = repo.join("desktop/src-tauri");
        let resource_dir = src_tauri.join("target/debug");
        let exe = resource_dir.join("arbor");

        // The previous fallback used resource_dir.parent(), which is `target`
        // and produced `uv --project target/python`.
        assert_eq!(
            default_python_dir(resource_dir.parent().unwrap()),
            resource_dir
                .parent()
                .unwrap()
                .join("python")
                .to_string_lossy()
        );

        let resolved = resolve_repo_dir(
            &no_env,
            Some(resource_dir.as_path()),
            Some(src_tauri.as_path()),
            Some(exe.as_path()),
            Some(src_tauri.as_path()),
        );
        assert_eq!(resolved, repo);
        assert_eq!(
            default_python_dir(&resolved),
            repo.join("python").to_string_lossy()
        );
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn relative_resource_dir_still_finds_repo_via_cwd() {
        let repo = fake_arbor_layout();
        let src_tauri = repo.join("desktop/src-tauri");
        let resolved = resolve_repo_dir(
            &no_env,
            Some(Path::new("target/debug")),
            Some(src_tauri.as_path()),
            None,
            None,
        );
        assert_eq!(resolved, repo);
        assert_eq!(
            default_python_dir(&PathBuf::from("target")),
            "target/python"
        );
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn arbor_repo_dir_env_wins_over_walk() {
        let repo = fake_arbor_layout();
        let other = unique_dir("arbor-other");
        let env = |k: &str| {
            if k == "ARBOR_REPO_DIR" {
                Some(other.to_string_lossy().into_owned())
            } else {
                None
            }
        };
        let resource = repo.join("desktop/src-tauri/target/debug");
        let src_tauri = repo.join("desktop/src-tauri");
        let resolved = resolve_repo_dir(
            &env,
            Some(resource.as_path()),
            Some(src_tauri.as_path()),
            None,
            Some(src_tauri.as_path()),
        );
        assert_eq!(resolved, other);
        let _ = std::fs::remove_dir_all(&repo);
        let _ = std::fs::remove_dir_all(&other);
    }

    #[test]
    fn resolve_repo_dir_returns_dot_when_nothing_matches() {
        let isolated = unique_dir("arbor-empty");
        let exe = isolated.join("bin/app");
        let resolved = resolve_repo_dir(
            &no_env,
            Some(isolated.as_path()),
            Some(isolated.as_path()),
            Some(exe.as_path()),
            Some(isolated.as_path()),
        );
        assert_eq!(resolved, PathBuf::from("."));
        let _ = std::fs::remove_dir_all(&isolated);
    }

    #[test]
    fn uv_project_missing_error_names_arbor_repo_dir() {
        let argv = vec![
            "uv".into(),
            "run".into(),
            "--project".into(),
            "target/python".into(),
            "arbor-worker".into(),
            "list-models".into(),
        ];
        let err = uv_project_missing_error(&argv).expect("missing project");
        assert!(err.contains("target/python"));
        assert!(err.contains("ARBOR_REPO_DIR"));
    }

    #[test]
    fn uv_project_missing_error_silent_when_pyproject_exists() {
        let repo = fake_arbor_layout();
        let python = repo.join("python").to_string_lossy().into_owned();
        let argv = vec![
            "uv".into(),
            "run".into(),
            "--project".into(),
            python,
            "arbor-worker".into(),
            "list-models".into(),
        ];
        assert_eq!(uv_project_missing_error(&argv), None);
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn worker_deadline_mapping() {
        assert_eq!(worker_deadline(&["check-auth"]), Duration::from_secs(15));
        assert_eq!(worker_deadline(&["list-models"]), Duration::from_secs(20));
        assert_eq!(worker_deadline(&["list-providers"]), Duration::from_secs(30));
        assert_eq!(
            worker_deadline(&["sync", "--root", "/k", "--show"]),
            Duration::from_secs(30)
        );
        assert_eq!(
            worker_deadline(&["sync", "--root", "/k"]),
            Duration::from_secs(120)
        );
        assert_eq!(worker_deadline(&["reindex"]), Duration::from_secs(300));
        assert_eq!(
            worker_deadline(&["skill-install"]),
            Duration::from_secs(300)
        );
        assert_eq!(worker_deadline(&["library-show"]), Duration::from_secs(30));
        // classify-import fingerprints every clashing file page by page.
        assert_eq!(
            worker_deadline(&[
                "classify-import", "--root", "/k", "--course", "Bio", "--files-file", "/t/f.json"
            ]),
            Duration::from_secs(600)
        );
    }

    #[cfg(unix)]
    fn fake_worker_script(name: &str, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;

        let path = std::env::temp_dir().join(format!("arbor-fake-worker-{name}-{}", std::process::id()));
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    #[cfg(unix)]
    #[test]
    fn run_worker_json_times_out_and_kills_slow_child() {
        let _guard = crate::worker::WORKER_ENV_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let start = Instant::now();
        let script = fake_worker_script("slow", "exec sleep 30");
        std::env::set_var("ARBOR_WORKER_CMD", script.to_string_lossy().as_ref());
        std::env::set_var("ARBOR_WORKER_NO_SIDECAR", "1");
        let err = run_worker_json_with_deadline(
            Path::new("/tmp"),
            &["probe"],
            &[],
            Duration::from_secs(1),
        )
        .unwrap_err();
        std::env::remove_var("ARBOR_WORKER_CMD");
        std::env::remove_var("ARBOR_WORKER_NO_SIDECAR");
        let _ = std::fs::remove_file(script);
        assert!(err.contains("worker timed out after 1s"));
        assert!(start.elapsed() < Duration::from_secs(3));
    }

    #[cfg(unix)]
    #[test]
    fn run_worker_json_timeout_kills_grandchild_holding_pipes() {
        let _guard = crate::worker::WORKER_ENV_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let start = Instant::now();
        // The shell forks a grandchild that inherits stdout, then waits on it.
        let script = fake_worker_script("grandchild", "sleep 30 &\nwait");
        std::env::set_var("ARBOR_WORKER_CMD", script.to_string_lossy().as_ref());
        std::env::set_var("ARBOR_WORKER_NO_SIDECAR", "1");
        let err = run_worker_json_with_deadline(
            Path::new("/tmp"),
            &["probe"],
            &[],
            Duration::from_secs(1),
        )
        .unwrap_err();
        std::env::remove_var("ARBOR_WORKER_CMD");
        std::env::remove_var("ARBOR_WORKER_NO_SIDECAR");
        let _ = std::fs::remove_file(script);
        assert!(err.contains("worker timed out after 1s"));
        assert!(start.elapsed() < Duration::from_secs(3));
    }

    #[cfg(unix)]
    #[test]
    fn run_worker_json_parses_json_from_fake_worker() {
        let _guard = crate::worker::WORKER_ENV_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let script = fake_worker_script("json", "echo '{\"ok\":true}'");
        std::env::set_var("ARBOR_WORKER_CMD", script.to_string_lossy().as_ref());
        std::env::set_var("ARBOR_WORKER_NO_SIDECAR", "1");
        let value = run_worker_json_with_deadline(
            Path::new("/tmp"),
            &["probe"],
            &[],
            Duration::from_secs(5),
        )
        .expect("json");
        std::env::remove_var("ARBOR_WORKER_CMD");
        std::env::remove_var("ARBOR_WORKER_NO_SIDECAR");
        let _ = std::fs::remove_file(script);
        assert_eq!(value["ok"], true);
    }

    #[cfg(unix)]
    #[test]
    fn run_worker_json_limits_concurrent_spawns() {
        let _guard = crate::worker::WORKER_ENV_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        TEST_SPAWN_HIGH_WATER.store(0, Ordering::SeqCst);
        let script = fake_worker_script("sleep-json", "sleep 2; echo '{\"ok\":true}'");
        std::env::set_var("ARBOR_WORKER_CMD", script.to_string_lossy().as_ref());
        std::env::set_var("ARBOR_WORKER_NO_SIDECAR", "1");
        let app_dir = Path::new("/tmp");
        let handles: Vec<_> = (0..5)
            .map(|_| {
                thread::spawn(move || {
                    run_worker_json_with_deadline(
                        app_dir,
                        &["probe"],
                        &[],
                        Duration::from_secs(30),
                    )
                })
            })
            .collect();
        for handle in handles {
            handle.join().expect("thread").expect("worker");
        }
        std::env::remove_var("ARBOR_WORKER_CMD");
        std::env::remove_var("ARBOR_WORKER_NO_SIDECAR");
        let _ = std::fs::remove_file(script);
        assert!(
            TEST_SPAWN_HIGH_WATER.load(Ordering::SeqCst) <= 3,
            "high water {}",
            TEST_SPAWN_HIGH_WATER.load(Ordering::SeqCst)
        );
    }

    #[test]
    fn cancel_and_plan_paths_are_per_job() {
        let a_cancel = cancel_file_path("job-a");
        let b_cancel = cancel_file_path("job-b");
        assert_ne!(a_cancel, b_cancel);
        assert_eq!(
            a_cancel.file_name().and_then(|n| n.to_str()),
            Some("arbor-cancel-job-a.flag")
        );
        assert_eq!(a_cancel.parent(), Some(std::env::temp_dir().as_path()));

        let a_plan = plan_file_path("job-a");
        assert_ne!(a_plan, plan_file_path("job-b"));
        assert_eq!(
            a_plan.file_name().and_then(|n| n.to_str()),
            Some("arbor-plan-job-a.json")
        );
    }

    #[test]
    fn update_args_carry_the_per_job_paths_and_leave_the_commit_to_rust() {
        let cancel = cancel_file_path("job-7").to_string_lossy().into_owned();
        let plan = plan_file_path("job-7").to_string_lossy().into_owned();
        let args = update_sub_args("/k", "m", "claude", &cancel, &plan);
        let after = |flag: &str| {
            let at = args.iter().position(|a| a == flag).expect(flag);
            args[at + 1].clone()
        };
        assert_eq!(after("--cancel-file"), cancel);
        assert_eq!(after("--plan"), plan);
        assert!(args.contains(&"--no-commit".to_string()));
    }

    #[test]
    fn generate_args_carry_the_cancel_file_and_leave_the_commit_to_rust() {
        let args = generate_sub_args(
            "/k",
            "Bio",
            "flashcards",
            false,
            false,
            Some("m".into()),
            "claude",
            None,
            false,
            None,
            Some("/tmp/arbor-cancel-job-9.flag"),
        );
        let at = args.iter().position(|a| a == "--cancel-file").expect("cancel flag");
        assert_eq!(args[at + 1], "/tmp/arbor-cancel-job-9.flag");
        assert!(args.contains(&"--no-commit".to_string()));

        let without = generate_sub_args(
            "/k", "Bio", "flashcards", false, false, None, "claude", None, false, None, None,
        );
        assert!(!without.contains(&"--cancel-file".to_string()));
    }

    #[cfg(unix)]
    fn job_argv(script: &Path) -> Vec<String> {
        let path = script.to_string_lossy().into_owned();
        resolve_worker_argv(
            &|key| (key == "ARBOR_WORKER_CMD").then(|| path.clone()),
            "/unused",
            &["update", "--root", "/k"],
            None,
        )
    }

    #[cfg(unix)]
    #[test]
    fn run_job_process_commits_after_a_nonzero_exit_when_commit_paths_were_emitted() {
        let script = fake_worker_script(
            "partial",
            "echo '{\"type\":\"run_started\"}'\n\
             echo '{\"type\":\"commit_paths\",\"paths\":[\"Bio/digests/a.md\",\"Bio/arbor-course.json\"]}'\n\
             echo '{\"type\":\"run_done\"}'\n\
             exit 1",
        );
        let mut lines = Vec::new();
        let mut committed_with = Vec::new();
        let outcome = run_job_process(
            &job_argv(&script),
            &[],
            |line| lines.push(line.to_string()),
            |paths| {
                committed_with.push(paths.to_vec());
                Ok(())
            },
        );
        let _ = std::fs::remove_file(script);
        assert_eq!(outcome.exit_code, 1, "the worker's own exit code is kept");
        assert_eq!(
            outcome.commit_paths,
            vec!["Bio/digests/a.md".to_string(), "Bio/arbor-course.json".to_string()]
        );
        assert!(outcome.committed);
        assert_eq!(outcome.commit_error, None);
        assert_eq!(
            committed_with,
            vec![vec!["Bio/digests/a.md".to_string(), "Bio/arbor-course.json".to_string()]]
        );
        assert_eq!(lines.len(), 3, "every worker line reaches on_line");
        assert_eq!(outcome.terminal_line, r#"{"type":"run_done"}"#);
    }

    #[cfg(unix)]
    #[test]
    fn run_job_process_does_not_commit_without_commit_paths() {
        let script = fake_worker_script(
            "nopaths",
            "echo '{\"type\":\"cancelled\"}'\nexit 0",
        );
        let mut commits = 0;
        let outcome = run_job_process(
            &job_argv(&script),
            &[],
            |_| {},
            |_| {
                commits += 1;
                Ok(())
            },
        );
        let _ = std::fs::remove_file(script);
        assert_eq!(commits, 0);
        assert!(!outcome.committed);
        assert!(outcome.commit_paths.is_empty());
        assert_eq!(outcome.exit_code, 0);
    }

    #[cfg(unix)]
    #[test]
    fn run_job_process_reports_a_failed_commit_without_losing_the_exit_code() {
        let script = fake_worker_script(
            "badcommit",
            "echo '{\"type\":\"commit_paths\",\"paths\":[\"Bio/a.md\"]}'\nexit 0",
        );
        let outcome = run_job_process(
            &job_argv(&script),
            &[],
            |_| {},
            |_| Err("index.lock exists".to_string()),
        );
        let _ = std::fs::remove_file(script);
        assert_eq!(outcome.exit_code, 0);
        assert!(!outcome.committed);
        assert_eq!(outcome.commit_error.as_deref(), Some("index.lock exists"));
    }

    #[cfg(unix)]
    #[test]
    fn run_job_process_passes_extra_env_to_the_worker() {
        let script = fake_worker_script(
            "env",
            "echo \"{\\\"type\\\":\\\"seen\\\",\\\"v\\\":\\\"$ARBOR_JOB_TEST_ENV\\\"}\"",
        );
        let mut lines = Vec::new();
        run_job_process(
            &job_argv(&script),
            &[("ARBOR_JOB_TEST_ENV", "42")],
            |line| lines.push(line.to_string()),
            |_| Ok(()),
        );
        let _ = std::fs::remove_file(script);
        assert_eq!(lines, vec![r#"{"type":"seen","v":"42"}"#.to_string()]);
    }

    #[test]
    fn run_job_process_reports_a_missing_uv_project_as_an_outcome() {
        // The early exit still returns an outcome, with the error as a worker line, so the
        // caller ends the job instead of leaving it running.
        let argv: Vec<String> = ["uv", "run", "--project", "/nonexistent/arbor/python", "arbor-worker", "update"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let mut lines = Vec::new();
        let mut commits = 0;
        let outcome = run_job_process(
            &argv,
            &[],
            |line| lines.push(line.to_string()),
            |_| {
                commits += 1;
                Ok(())
            },
        );
        assert_eq!(commits, 0);
        assert_eq!(outcome.exit_code, -1);
        assert!(!outcome.committed);
        let value: serde_json::Value = serde_json::from_str(&outcome.terminal_line).unwrap();
        assert_eq!(value["type"], "error");
        assert!(value["message"].as_str().unwrap().contains("ARBOR_REPO_DIR"));
        assert_eq!(lines, vec![outcome.terminal_line.clone()]);
    }

    #[test]
    fn run_job_process_reports_a_worker_that_cannot_start_as_an_outcome() {
        let argv = vec!["/nonexistent/arbor-worker-binary".to_string(), "update".to_string()];
        let mut lines = Vec::new();
        let outcome = run_job_process(&argv, &[], |line| lines.push(line.to_string()), |_| Ok(()));
        assert_eq!(outcome.exit_code, -1);
        let value: serde_json::Value = serde_json::from_str(&outcome.terminal_line).unwrap();
        assert_eq!(value["type"], "error");
        assert!(value["message"].as_str().unwrap().starts_with("failed to launch worker"));
        assert_eq!(lines.len(), 1);
    }

    #[test]
    fn owed_sync_args_manual_sync_has_no_if_enabled_and_a_commit_sync_has() {
        use crate::job_scheduler::SyncKind;
        assert_eq!(
            owed_sync_args("/k", SyncKind::Manual),
            vec!["sync", "--root", "/k"]
        );
        assert_eq!(
            owed_sync_args("/k", SyncKind::Commit),
            vec!["sync", "--root", "/k", "--if-enabled"]
        );
    }

    #[test]
    fn classify_sync_result_forwards_sync_done_only_when_a_clean_sync_changed_head() {
        use crate::job_scheduler::SyncOutcome;

        let pulled = classify_sync_result(Ok(serde_json::json!({
            "ok": true, "action": "integrated", "commit": "55f96fc", "head_changed": true
        })));
        assert_eq!(pulled.outcome, SyncOutcome::Ok);
        let line: serde_json::Value =
            serde_json::from_str(pulled.done_line.as_deref().expect("a pull must reload the library"))
                .unwrap();
        assert_eq!(line["type"], "sync_done");
        assert_eq!(line["action"], "integrated");
        assert_eq!(line["commit"], "55f96fc");

        let pushed = classify_sync_result(Ok(serde_json::json!({
            "ok": true, "action": "pushed", "commit": "6d6660d", "head_changed": false
        })));
        assert!(pushed.done_line.is_none());
        let skipped = classify_sync_result(Ok(serde_json::json!({
            "ok": true, "action": "skipped", "reason": "off"
        })));
        assert!(skipped.done_line.is_none());
        let failed = classify_sync_result(Err("boom".to_string()));
        assert!(failed.done_line.is_none());
    }

    #[test]
    fn classify_sync_result_maps_a_clean_report_a_conflict_event_a_conflict_report_and_an_error() {
        use crate::job_scheduler::SyncOutcome;

        let clean = classify_sync_result(Ok(serde_json::json!({"ok": true, "action": "pushed"})));
        assert_eq!(clean.outcome, SyncOutcome::Ok);
        assert!(clean.conflict_line.is_none() && clean.warning.is_none());

        // `sync --if-enabled` exits 2 after printing the conflict event itself.
        let event = classify_sync_result(Ok(
            serde_json::json!({"type": "sync_conflict", "files": ["Bio/course.md"], "message": "m"}),
        ));
        assert_eq!(event.outcome, SyncOutcome::Conflict);
        let line: serde_json::Value = serde_json::from_str(&event.conflict_line.unwrap()).unwrap();
        assert_eq!(line["type"], "sync_conflict");
        assert_eq!(line["files"][0], "Bio/course.md");

        // A plain `sync` reports the conflict as a result instead.
        let report = classify_sync_result(Ok(
            serde_json::json!({"ok": false, "action": "conflict", "files": ["A.md", "B.md"]}),
        ));
        assert_eq!(report.outcome, SyncOutcome::Conflict);
        let line: serde_json::Value = serde_json::from_str(&report.conflict_line.unwrap()).unwrap();
        assert_eq!(line["type"], "sync_conflict");
        assert_eq!(line["message"], "Sync conflict in: A.md, B.md");

        let failed = classify_sync_result(Err("network down".to_string()));
        assert_eq!(failed.outcome, SyncOutcome::Failed);
        assert_eq!(failed.warning.as_deref(), Some("network down"));
        assert!(failed.conflict_line.is_none());
    }

    #[test]
    fn reports_sync_conflict_reads_the_conflict_event_and_the_conflict_report_and_nothing_else() {
        assert!(reports_sync_conflict(&serde_json::json!({"type": "sync_conflict", "files": ["A.md"]})));
        assert!(reports_sync_conflict(
            &serde_json::json!({"ok": false, "action": "conflict", "files": ["A.md"]})
        ));
        assert!(!reports_sync_conflict(&serde_json::json!({"ok": true, "action": "pushed"})));
        assert!(!reports_sync_conflict(&serde_json::json!({"ok": true, "action": "conflict"})));
        assert!(!reports_sync_conflict(&serde_json::json!({"id": "fc-1"})));
        assert!(!reports_sync_conflict(&serde_json::json!(["conflict"])));
    }

    #[test]
    fn root_arg_names_the_library_a_worker_call_runs_in() {
        assert_eq!(root_arg(&["append-card", "--root", "/k", "--course", "A"]), Some("/k"));
        assert_eq!(root_arg(&["sync", "--root", "/k"]), Some("/k"));
        assert_eq!(root_arg(&["list-courses"]), None);
        assert_eq!(root_arg(&["sync", "--root"]), None, "a flag with no value names nothing");
        assert_eq!(root_arg(&["x", "--course", "--root"]), None);
    }

    #[test]
    fn commit_written_args_always_pass_no_sync_and_list_the_paths_after_the_separator() {
        let paths = vec!["Bio/digests/a.md".to_string(), "Bio/course.md".to_string()];
        assert_eq!(
            commit_written_args("/k", "Update Bio", false, &paths),
            vec![
                "commit-written", "--root", "/k", "--message", "Update Bio", "--no-sync", "--",
                "Bio/digests/a.md", "Bio/course.md",
            ]
        );
        let indexed = commit_written_args("/k", "m", true, &paths);
        assert!(indexed.contains(&"--no-sync".to_string()));
        let index_at = indexed.iter().position(|a| a == "--index").unwrap();
        let separator_at = indexed.iter().position(|a| a == "--").unwrap();
        assert!(index_at < separator_at, "--index is a flag, not a path");
    }

    fn ssh_worker() -> WorkerTransport {
        WorkerTransport::Ssh {
            host: "h".into(),
            port: 22,
            user: None,
            identity_file: None,
            worker_cmd: "arbor-worker".into(),
            remote_root: "/r".into(),
        }
    }

    #[test]
    fn update_plan_json_keeps_picked_files_and_empties_them_for_a_plan_at_start_job() {
        let picked = vec![crate::job_scheduler::Selection {
            path: "Bio/a.pdf".to_string(),
            ranges: None,
        }];
        let courses = vec!["Bio".to_string()];

        let manual: serde_json::Value = serde_json::from_str(&update_plan_json(
            &picked,
            &courses,
            false,
            &WorkerTransport::Local,
        ))
        .unwrap();
        assert_eq!(manual["selections"][0]["path"], "Bio/a.pdf");
        assert_eq!(manual["courses"], serde_json::json!(["Bio"]));

        let watch: serde_json::Value = serde_json::from_str(&update_plan_json(
            &picked,
            &courses,
            true,
            &WorkerTransport::Local,
        ))
        .unwrap();
        assert_eq!(watch["selections"], serde_json::json!([]));
        assert_eq!(watch["courses"], serde_json::json!(["Bio"]));
    }

    #[test]
    fn update_plan_json_writes_remote_true_as_a_boolean_for_an_ssh_job() {
        // D23, Q188, Q216: the worker skips the hold-back of a `different` file only for a
        // top-level boolean `true`, so a string "true" would not do.
        let picked = vec![crate::job_scheduler::Selection {
            path: "Bio/a.pdf".to_string(),
            ranges: None,
        }];
        let courses = vec!["Bio".to_string()];

        let plan: serde_json::Value =
            serde_json::from_str(&update_plan_json(&picked, &courses, false, &ssh_worker()))
                .unwrap();

        assert_eq!(plan["remote"], serde_json::Value::Bool(true));
        assert_eq!(plan["selections"][0]["path"], "Bio/a.pdf");
        assert_eq!(plan["courses"], serde_json::json!(["Bio"]));
    }

    #[test]
    fn update_plan_json_leaves_the_remote_key_out_for_a_local_job() {
        let picked = vec![crate::job_scheduler::Selection {
            path: "Bio/a.pdf".to_string(),
            ranges: None,
        }];
        let courses = vec!["Bio".to_string()];

        let plan: serde_json::Value = serde_json::from_str(&update_plan_json(
            &picked,
            &courses,
            false,
            &WorkerTransport::Local,
        ))
        .unwrap();

        let mut keys: Vec<&String> = plan.as_object().unwrap().keys().collect();
        keys.sort();
        assert_eq!(keys, ["courses", "selections"]);
    }

    #[test]
    fn update_plan_json_still_empties_the_selections_of_a_plan_at_start_ssh_job() {
        let picked = vec![crate::job_scheduler::Selection {
            path: "Bio/a.pdf".to_string(),
            ranges: None,
        }];
        let courses = vec!["Bio".to_string()];

        let plan: serde_json::Value =
            serde_json::from_str(&update_plan_json(&picked, &courses, true, &ssh_worker()))
                .unwrap();

        assert_eq!(plan["selections"], serde_json::json!([]));
        assert_eq!(plan["courses"], serde_json::json!(["Bio"]));
        assert_eq!(plan["remote"], serde_json::Value::Bool(true));
    }
}
