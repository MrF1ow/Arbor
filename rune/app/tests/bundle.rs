//! `rune/scripts/bundle.sh`, run from a copy in a temp checkout with stub `cargo`, `rune`, `codesign` and
//! `mv` programs first on PATH. Nothing here calls the real cargo, downloads anything or builds a
//! release (`cargo test` is already running, and a real bundle takes minutes); the real script is run
//! by hand.

#[cfg(not(target_os = "macos"))]
#[test]
fn bundle_sh_is_tested_on_macos_only() {
    eprintln!(
        "SKIPPED: bundle.sh needs /usr/bin/lockf and codesign, so its tests run on macOS only"
    );
}

#[cfg(target_os = "macos")]
mod mac {
    use std::collections::BTreeMap;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::process::{Child, Command, Output, Stdio};
    use std::time::{Duration, Instant};

    /// What a test case changes about its tree, the environment it runs with, and the words it expects.
    type Setup = fn(&Tree);
    type Env = &'static [(&'static str, &'static str)];
    type Words = &'static [&'static str];

    const SCRIPT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../scripts/bundle.sh");
    const WORKSPACE_TOML: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../Cargo.toml");

    const MIC: &str = "--mic=Arbor uses the microphone when you dictate a chat message.";
    const SPEECH: &str = "NSSpeechRecognitionUsageDescription=Arbor uses speech recognition to turn dictation into text.";

    /// Logs the call (arguments NUL-separated, the call ended by 0x1e), then installs the stub `rune`.
    const STUB_CARGO: &str = r#"#!/bin/bash
exec 9>&-
{ printf 'cargo\0'; for a in "$@"; do printf '%s\0' "$a"; done; printf '\x1e'; } >> "$STUB_LOG"
if [ "$1" = install ]; then
  if [ -n "${STUB_INSTALL_FAIL:-}" ]; then echo "error: stub install failed" >&2; exit 101; fi
  root=""; prev=""
  for a in "$@"; do [ "$prev" = --root ] && root="$a"; prev="$a"; done
  mkdir -p "$root/bin" && cp "$STUB_RUNE" "$root/bin/rune" && chmod +x "$root/bin/rune"
  exit 0
fi
echo "stub cargo: unexpected call: $*" >&2
exit 99
"#;

    /// Logs the call and what it saw (`CARGO`, the `cargo` on PATH, the folder it ran in), then makes
    /// `<-o>/<--name>.app` (and refuses to start where one is left over); the STUB_ variables switch it to
    /// blocking (for at most `STUB_WAIT_TRIES` * 50 ms, 60 s by default), with its half-built output in
    /// place, or to a failure. It closes the cargo build lock's descriptor so it can't outlive a test
    /// holding that lock.
    const STUB_RUNE: &str = r#"#!/bin/bash
exec 9>&-
{ printf 'rune\0'; for a in "$@"; do printf '%s\0' "$a"; done
  printf 'CARGO=%s\0' "${CARGO-unset}"; printf 'cargo=%s\0' "$(command -v cargo)"; printf 'cwd=%s\0' "$PWD"; printf '\x1e'; } >> "$STUB_LOG"
out=""; name=""; prev=""
for a in "$@"; do
  [ "$prev" = -o ] && out="$a"
  [ "$prev" = --name ] && name="$a"
  prev="$a"
done
if [ -e "$out/$name.app" ]; then
  echo "stub rune: $out/$name.app is left over from an earlier run" >&2
  exit 9
fi
if [ -n "${STUB_WAIT_FOR:-}" ]; then
  mkdir -p "$out/$name.app/half-built"
  echo "$PPID" > "$STUB_PID_FILE"
  echo "$$" > "$STUB_PID_FILE.stub"
  : > "$STUB_STARTED"
  tries=${STUB_WAIT_TRIES:-1200}
  while [ ! -e "$STUB_WAIT_FOR" ]; do
    tries=$((tries - 1))
    if [ "$tries" -lt 0 ]; then echo "stub rune: gave up waiting" >&2; exit 8; fi
    sleep 0.05
  done
fi
if [ -n "${STUB_RUNE_FAIL:-}" ]; then
  mkdir -p "$out/$name.app/half-built"
  echo "error: stub rune bundle failed" >&2
  exit 7
fi
[ -n "${STUB_RUNE_NOTHING:-}" ] && exit 0
mkdir -p "$out/$name.app/Contents/MacOS"
printf '%s' "${STUB_BUILD:-new}" > "$out/$name.app/Contents/MacOS/arbor-rune"
chmod +x "$out/$name.app/Contents/MacOS/arbor-rune"
"#;

    const STUB_CODESIGN: &str = r#"#!/bin/bash
exec 9>&-
{ printf 'codesign\0'; for a in "$@"; do printf '%s\0' "$a"; done; printf '\x1e'; } >> "$STUB_LOG"
if [ -n "${STUB_CODESIGN_FAIL:-}" ]; then echo "stub codesign: invalid signature" >&2; exit 1; fi
"#;

    /// `mv`, except that the move into `STUB_KILL_ON_MOVE_INTO` kills the script that asked for it, as a
    /// power cut between the two moves of the swap would, and the move of `<STUB_PLANT_AFTER_MOVING_ASIDE>`
    /// to `<it>.old` is followed by another app turning up at `<it>`.
    const STUB_MV: &str = r#"#!/bin/bash
exec 9>&-
last=""
for a in "$@"; do last="$a"; done
if [ -n "${STUB_KILL_ON_MOVE_INTO:-}" ] && [ "$last" = "$STUB_KILL_ON_MOVE_INTO" ]; then
  kill -9 "$PPID"
  exit 137
fi
if [ -n "${STUB_PLANT_AFTER_MOVING_ASIDE:-}" ] && [ "$last" = "$STUB_PLANT_AFTER_MOVING_ASIDE.old" ]; then
  /bin/mv "$@" || exit $?
  mkdir -p "$STUB_PLANT_AFTER_MOVING_ASIDE/Contents/MacOS"
  printf planted > "$STUB_PLANT_AFTER_MOVING_ASIDE/Contents/MacOS/arbor-rune"
  exit 0
fi
exec /bin/mv "$@"
"#;

    /// A copy of the script in a temp checkout (`<base>/<checkout>/rune/...`) and the stub programs
    /// (`<base>/stubs`), which a run puts first on PATH.
    struct Tree {
        base: PathBuf,
        checkout: PathBuf,
        rune: PathBuf,
        stubs: PathBuf,
        log: PathBuf,
    }

    fn write_exec(path: &Path, text: &str) {
        fs::write(path, text).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    impl Tree {
        fn new(label: &str) -> Tree {
            Tree::in_folder(label, "checkout")
        }

        /// `folder` is the checkout's path below the temp base (it may have several parts).
        fn in_folder(label: &str, folder: &str) -> Tree {
            let base = Path::new(env!("CARGO_TARGET_TMPDIR"))
                .join(format!("bundle-{label}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&base);
            fs::create_dir_all(&base).unwrap();
            let base = base.canonicalize().unwrap();
            let checkout = base.join(folder);
            let rune = checkout.join("rune");
            fs::create_dir_all(rune.join("scripts")).unwrap();
            fs::create_dir_all(rune.join("app/assets")).unwrap();
            fs::copy(SCRIPT, rune.join("scripts/bundle.sh")).unwrap();
            fs::copy(WORKSPACE_TOML, rune.join("Cargo.toml")).unwrap();
            fs::write(rune.join("app/assets/icon.icns"), b"icns").unwrap();
            let stubs = base.join("stubs");
            fs::create_dir_all(&stubs).unwrap();
            write_exec(&stubs.join("cargo"), STUB_CARGO);
            write_exec(&stubs.join("rune-stub"), STUB_RUNE);
            write_exec(&stubs.join("codesign"), STUB_CODESIGN);
            write_exec(&stubs.join("mv"), STUB_MV);
            Tree {
                log: base.join("calls.log"),
                base,
                checkout,
                rune,
                stubs,
            }
        }

        fn script(&self) -> PathBuf {
            self.rune.join("scripts/bundle.sh")
        }
        fn bundle_dir(&self) -> PathBuf {
            self.rune.join("target/bundle")
        }
        fn app(&self) -> PathBuf {
            self.bundle_dir().join("Arbor.app")
        }
        fn cargo_toml(&self) -> PathBuf {
            self.rune.join("Cargo.toml")
        }

        /// `program args...` run from `cwd` under a clean environment: the stubs first on PATH, and
        /// only what `env` adds.
        fn command_in(
            &self,
            cwd: &Path,
            program: &str,
            args: &[&str],
            env: &[(&str, &str)],
        ) -> Command {
            let mut command = Command::new(program);
            command
                .args(args)
                .current_dir(cwd)
                .env_clear()
                .env("HOME", &self.base)
                .env("PATH", format!("{}:/usr/bin:/bin", self.stubs.display()))
                .env("STUB_LOG", &self.log)
                .env("STUB_RUNE", self.stubs.join("rune-stub"))
                .envs(env.iter().copied());
            command
        }

        /// The script by its absolute path (its `#!` line picks bash), from outside the checkout.
        fn command(&self, env: &[(&str, &str)]) -> Command {
            let script = self.script();
            self.command_in(&self.base, script.to_str().unwrap(), &[], env)
        }

        fn run(&self, env: &[(&str, &str)]) -> Output {
            self.command(env).output().unwrap()
        }

        /// Every program the script ran: its name, then its arguments (and for `rune`, what it saw).
        fn calls(&self) -> Vec<Vec<String>> {
            let Ok(bytes) = fs::read(&self.log) else {
                return Vec::new();
            };
            bytes
                .split(|b| *b == 0x1e)
                .filter(|call| !call.is_empty())
                .map(|call| {
                    call.split(|b| *b == 0)
                        .filter(|field| !field.is_empty())
                        .map(|field| String::from_utf8_lossy(field).into_owned())
                        .collect()
                })
                .collect()
        }

        fn calls_of(&self, program: &str) -> Vec<Vec<String>> {
            self.calls()
                .into_iter()
                .filter(|call| call[0] == program)
                .map(|call| call[1..].to_vec())
                .collect()
        }

        /// A last good app already in place, for a failed run to leave alone.
        fn seed_old_app(&self) -> BTreeMap<String, Vec<u8>> {
            let bin = self.app().join("Contents/MacOS");
            fs::create_dir_all(&bin).unwrap();
            fs::write(bin.join("arbor-rune"), b"old").unwrap();
            fs::write(self.app().join("Contents/Info.plist"), b"old plist").unwrap();
            snapshot(&self.app())
        }

        fn app_binary(&self) -> String {
            fs::read_to_string(self.app().join("Contents/MacOS/arbor-rune")).unwrap_or_default()
        }

        /// Switches the workspace manifest's text: replaces `from` with `to` (which must be there).
        fn edit_manifest(&self, from: &str, to: &[u8]) {
            let text = fs::read(self.cargo_toml()).unwrap();
            let at =
                find(&text, from.as_bytes()).unwrap_or_else(|| panic!("{from} not in Cargo.toml"));
            let mut edited = text[..at].to_vec();
            edited.extend_from_slice(to);
            edited.extend_from_slice(&text[at + from.len()..]);
            fs::write(self.cargo_toml(), edited).unwrap();
        }
    }

    impl Drop for Tree {
        fn drop(&mut self) {
            if !std::thread::panicking() {
                let _ = fs::remove_dir_all(&self.base);
            }
        }
    }

    fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
        haystack.windows(needle.len()).position(|w| w == needle)
    }

    /// Every file under `dir` with its bytes, by path: two equal snapshots are byte-identical trees.
    fn snapshot(dir: &Path) -> BTreeMap<String, Vec<u8>> {
        fn walk(root: &Path, dir: &Path, into: &mut BTreeMap<String, Vec<u8>>) {
            for entry in fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                let name = path.strip_prefix(root).unwrap().display().to_string();
                if path.is_dir() {
                    into.insert(format!("{name}/"), Vec::new());
                    walk(root, &path, into);
                } else {
                    into.insert(name, fs::read(&path).unwrap());
                }
            }
        }
        let mut into = BTreeMap::new();
        walk(dir, dir, &mut into);
        into
    }

    fn text(bytes: &[u8]) -> String {
        String::from_utf8_lossy(bytes).into_owned()
    }

    /// The workspace's version, Rune git URL and rev as the `toml` crate reads them: the expected
    /// values come from there, not from the script's own parsing.
    fn manifest_facts() -> (String, String, String) {
        let manifest: toml::Table = fs::read_to_string(WORKSPACE_TOML).unwrap().parse().unwrap();
        let version = manifest["workspace"]["package"]["version"]
            .as_str()
            .unwrap();
        let rune = &manifest["workspace"]["dependencies"]["rune"];
        (
            version.to_string(),
            rune["git"].as_str().unwrap().to_string(),
            rune["rev"].as_str().unwrap().to_string(),
        )
    }

    fn wait_for(path: &Path) {
        let start = Instant::now();
        while !path.exists() {
            assert!(
                start.elapsed() < Duration::from_secs(60),
                "{} never appeared",
                path.display()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn no_leftovers(tree: &Tree) {
        assert!(
            !tree.bundle_dir().join(".tmp").exists(),
            "the temp folder is left behind"
        );
        assert!(
            !tree.bundle_dir().join("Arbor.app.old").exists(),
            "the old app is left behind"
        );
    }

    #[test]
    fn a_run_builds_the_app_and_gives_rune_bundle_its_id_version_and_both_usage_strings() {
        let tree = Tree::new("flags");
        let out = tree.run(&[("CARGO", "/nowhere/real/cargo")]);
        assert!(out.status.success(), "{}", text(&out.stderr));
        let (version, git, rev) = manifest_facts();

        assert_eq!(
            tree.calls_of("cargo"),
            vec![vec![
                "install".to_string(),
                "--git".into(),
                git,
                "--rev".into(),
                rev,
                "rune-cli".into(),
                "--root".into(),
                tree.rune.join("target/tools").display().to_string(),
            ]]
        );
        let bundle = &tree.calls_of("rune");
        assert_eq!(bundle.len(), 1, "{bundle:?}");
        let staging = tree.bundle_dir().join(".tmp").display().to_string();
        let icon = tree.rune.join("app/assets/icon.icns").display().to_string();
        let target = tree.rune.join("target").display().to_string();
        let given: Vec<&str> = bundle[0].iter().map(String::as_str).collect();
        assert_eq!(
            given,
            [
                "bundle",
                "-p",
                "arbor-rune",
                "--bin",
                "arbor-rune",
                "--id",
                "com.arbor.rune",
                "--name",
                "Arbor",
                "--version",
                version.as_str(),
                "--target",
                "aarch64-apple-darwin",
                "--icon",
                icon.as_str(),
                "--sign-identity",
                "-",
                "-F",
                "tooling",
                // the folder cargo builds in and the folder rune bundle packs from, the same one
                "--target-dir",
                target.as_str(),
                // the inline form: the pinned rune bundle exits 2 on `--mic <text>`
                MIC,
                "--usage",
                SPEECH,
                "-o",
                staging.as_str(),
                // what the stub saw of its environment
                "CARGO=unset",
                &format!("cargo={}/cargo", tree.stubs.display()),
                &format!("cwd={}", tree.rune.display()),
            ]
        );
        assert_eq!(tree.app_binary(), "new");
        assert_eq!(
            tree.calls_of("codesign"),
            vec![vec![
                "--verify".to_string(),
                "--deep".into(),
                "--strict".into(),
                format!("{staging}/Arbor.app"),
            ]]
        );
        no_leftovers(&tree);
    }

    #[test]
    fn the_script_works_from_any_current_folder() {
        let tree = Tree::new("cwd");
        let script = tree.script();
        let script = script.to_str().unwrap();
        let invocations: Vec<(&str, PathBuf, &str, Vec<&str>)> = vec![
            (
                "relative, from the checkout",
                tree.checkout.clone(),
                "./rune/scripts/bundle.sh",
                vec![],
            ),
            (
                "relative, from its own folder",
                tree.rune.join("scripts"),
                "./bundle.sh",
                vec![],
            ),
            (
                "through bash, from /",
                PathBuf::from("/"),
                "/bin/bash",
                vec![script],
            ),
            (
                "through bash and a relative path, from rune",
                tree.rune.clone(),
                "/bin/bash",
                vec!["scripts/bundle.sh"],
            ),
        ];
        for (what, cwd, program, args) in invocations {
            let out = tree.command_in(&cwd, program, &args, &[]).output().unwrap();
            assert!(out.status.success(), "{what}: {}", text(&out.stderr));
            assert_eq!(tree.app_binary(), "new", "{what}");
            let seen = tree.calls_of("rune");
            assert_eq!(
                seen.last().unwrap().last().unwrap(),
                &format!("cwd={}", tree.rune.display()),
                "{what}: rune bundle runs in rune/"
            );
        }
    }

    #[test]
    fn the_stamp_skips_the_install_until_the_rev_changes_and_a_failed_install_leaves_no_stamp() {
        let tree = Tree::new("stamp");
        let (_, _, rev) = manifest_facts();
        assert!(tree.run(&[]).status.success());
        assert_eq!(tree.calls_of("cargo").len(), 1, "the first run installs");

        let again = tree.run(&[]);
        assert!(again.status.success());
        assert_eq!(
            tree.calls_of("cargo").len(),
            1,
            "the second run finds the stamp"
        );
        assert!(
            text(&again.stdout).contains("already installed"),
            "{}",
            text(&again.stdout)
        );
        assert_eq!(tree.calls_of("rune").len(), 2, "but still builds");

        // a moved pin installs again, and an install that fails writes no stamp, so the next run retries
        tree.edit_manifest(&rev, b"abcdef0");
        let failed = tree.run(&[("STUB_INSTALL_FAIL", "1")]);
        assert_eq!(failed.status.code(), Some(1));
        assert_eq!(tree.calls_of("cargo").len(), 2);
        let retried = tree.run(&[]);
        assert!(retried.status.success(), "{}", text(&retried.stderr));
        let installs = tree.calls_of("cargo");
        assert_eq!(installs.len(), 3, "{installs:?}");
        assert!(
            installs[2].contains(&"abcdef0".to_string()),
            "{:?}",
            installs[2]
        );
        assert_eq!(tree.calls_of("rune").len(), 3);
    }

    #[test]
    fn a_missing_tool_or_input_stops_with_its_step_and_exit_1() {
        let cases: Vec<(&str, Setup, Env, Words, bool)> = vec![
            (
                "cargo is not on PATH",
                |t| fs::remove_file(t.stubs.join("cargo")).unwrap(),
                &[],
                &["bundle.sh: cargo is not on PATH"],
                false,
            ),
            (
                "the pinned rune-cli does not install",
                |_| {},
                &[("STUB_INSTALL_FAIL", "1")],
                &[
                    "error: stub install failed",
                    "bundle.sh: cargo install of rune-cli failed",
                ],
                true,
            ),
            (
                "the icon is missing",
                |t| fs::remove_file(t.rune.join("app/assets/icon.icns")).unwrap(),
                &[],
                &["bundle.sh: the icon is missing"],
                false,
            ),
            (
                "app/ is gone",
                |t| fs::remove_dir_all(t.rune.join("app")).unwrap(),
                &[],
                &["bundle.sh: this is not a rune/ checkout"],
                false,
            ),
            (
                "the workspace version is gone",
                |t| t.edit_manifest("version = \"0.6.3\"", b""),
                &[],
                &["bundle.sh: cannot read the workspace version"],
                false,
            ),
            (
                "Cargo.toml is gone",
                |t| fs::remove_file(t.cargo_toml()).unwrap(),
                &[],
                &["bundle.sh: this is not a rune/ checkout"],
                false,
            ),
            (
                "the Rune rev is gone",
                |t| {
                    t.edit_manifest(
                        "rev = \"c20a856f\", features = [\"native-file-dialog\", \"woff2\"]",
                        b"",
                    )
                },
                &[],
                &["bundle.sh: cannot read the Rune rev"],
                false,
            ),
        ];
        for (what, setup, env, wanted, calls_cargo) in cases {
            let tree = Tree::new("missing");
            let old = tree.seed_old_app();
            setup(&tree);
            let out = tree.run(env);
            let stderr = text(&out.stderr);
            assert_eq!(out.status.code(), Some(1), "{what}: {stderr}");
            for want in wanted {
                assert!(stderr.contains(want), "{what}: wanted {want:?} in {stderr}");
            }
            assert_eq!(
                tree.calls_of("rune").len(),
                0,
                "{what}: rune bundle must not run"
            );
            assert_eq!(!tree.calls_of("cargo").is_empty(), calls_cargo, "{what}");
            assert_eq!(
                snapshot(&tree.app()),
                old,
                "{what}: the last good app changed"
            );
            no_leftovers(&tree);
            assert!(
                !tree.rune.join("target/tools/.rune-cli-rev").exists(),
                "{what}: a stamp without an install"
            );
        }
    }

    #[test]
    fn a_failed_rune_bundle_or_signature_stops_with_that_step_and_leaves_the_last_good_app() {
        let cases: [(&str, Env, Words); 3] = [
            (
                "rune bundle exits non-zero",
                &[("STUB_RUNE_FAIL", "1")],
                &[
                    "error: stub rune bundle failed",
                    "bundle.sh: rune bundle failed",
                ],
            ),
            (
                "rune bundle finishes without the app",
                &[("STUB_RUNE_NOTHING", "1")],
                &[
                    "bundle.sh: rune bundle finished but",
                    "arbor-rune is missing",
                ],
            ),
            (
                "the signature does not verify",
                &[("STUB_CODESIGN_FAIL", "1")],
                &[
                    "stub codesign: invalid signature",
                    "bundle.sh: the signature of the new Arbor.app does not verify",
                ],
            ),
        ];
        for (what, env, wanted) in cases {
            let tree = Tree::new("failed");
            let old = tree.seed_old_app();
            let out = tree.run(env);
            let stderr = text(&out.stderr);
            assert_eq!(out.status.code(), Some(1), "{what}: {stderr}");
            for want in wanted {
                assert!(stderr.contains(want), "{what}: wanted {want:?} in {stderr}");
            }
            assert!(
                stderr.contains("the last good Arbor.app is untouched"),
                "{what}: {stderr}"
            );
            assert_eq!(
                snapshot(&tree.app()),
                old,
                "{what}: the last good app changed"
            );
            no_leftovers(&tree);
            // and the run after the failure builds
            let next = tree.run(&[]);
            assert!(next.status.success(), "{what}: {}", text(&next.stderr));
            assert_eq!(tree.app_binary(), "new", "{what}");
        }
    }

    /// A run with its stub `rune` held open, for the tests that need a run in progress. Dropping it, as a
    /// failing assertion does, stops the script and the stub (they would otherwise loop on, holding
    /// whatever descriptors they inherited).
    struct Held {
        child: Option<Child>,
        release: PathBuf,
        pid_file: PathBuf,
        base: PathBuf,
    }

    impl Held {
        fn start(tree: &Tree) -> Held {
            let release = tree.base.join("release");
            let started = tree.base.join("started");
            let pid_file = tree.base.join("script.pid");
            let child = tree
                .command(&[
                    ("STUB_WAIT_FOR", release.to_str().unwrap()),
                    ("STUB_STARTED", started.to_str().unwrap()),
                    ("STUB_PID_FILE", pid_file.to_str().unwrap()),
                ])
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            // the guard exists before the wait, so a wait that runs out still stops the run
            let held = Held {
                child: Some(child),
                release,
                pid_file,
                base: tree.base.clone(),
            };
            wait_for(&started);
            held
        }

        /// The pid of the bash running the script (the stub `rune`'s parent).
        fn script_pid(&self) -> String {
            read_pid(&self.pid_file).unwrap()
        }

        fn stub_pid(&self) -> String {
            read_pid(&self.pid_file.with_extension("pid.stub")).unwrap()
        }

        fn release(&self) {
            fs::write(&self.release, b"").unwrap();
        }

        fn wait(&mut self) {
            self.child.as_mut().unwrap().wait().unwrap();
        }

        /// Lets the run finish and returns what it printed.
        fn finish(mut self) -> Output {
            self.release();
            self.child.take().unwrap().wait_with_output().unwrap()
        }
    }

    impl Drop for Held {
        fn drop(&mut self) {
            if let Some(mut child) = self.child.take() {
                let _ = child.kill();
                let _ = child.wait();
            }
            if let Some(pid) = read_pid(&self.pid_file.with_extension("pid.stub")) {
                if runs_from(&pid, &self.base) {
                    let _ = Command::new("/bin/kill").args(["-9", &pid]).output();
                }
            }
        }
    }

    fn read_pid(path: &Path) -> Option<String> {
        Some(fs::read_to_string(path).ok()?.trim().to_string()).filter(|pid| !pid.is_empty())
    }

    /// Whether `pid` still runs a program from the test tree `base` (not a pid some other program has
    /// since been given).
    fn runs_from(pid: &str, base: &Path) -> bool {
        let out = Command::new("/bin/ps")
            .args(["-p", pid, "-o", "command="])
            .output()
            .unwrap();
        text(&out.stdout).contains(base.to_str().unwrap())
    }

    fn alive(pid: &str) -> bool {
        Command::new("/bin/kill")
            .args(["-0", pid])
            .output()
            .unwrap()
            .status
            .success()
    }

    #[test]
    fn a_second_run_while_one_holds_the_lock_is_refused() {
        let tree = Tree::new("lock");
        let first = Held::start(&tree);
        let second = tree.run(&[]);
        assert_eq!(second.status.code(), Some(1), "{}", text(&second.stderr));
        assert_eq!(text(&second.stderr), "bundle.sh is already running.\n");
        assert_eq!(text(&second.stdout), "");
        assert_eq!(
            tree.calls_of("rune").len(),
            1,
            "the refused run built nothing"
        );
        assert!(!tree.app().exists());

        let done = first.finish();
        assert!(done.status.success(), "{}", text(&done.stderr));
        assert_eq!(tree.app_binary(), "new");
        let third = tree.run(&[]);
        assert!(
            third.status.success(),
            "the lock is free once the first run ends"
        );
    }

    #[test]
    fn a_killed_run_keeps_the_lock_while_its_work_goes_on_and_leaves_the_last_good_app() {
        let tree = Tree::new("killed");
        let old = tree.seed_old_app();
        let mut first = Held::start(&tree);
        let kill = Command::new("/bin/kill")
            .args(["-9", &first.script_pid()])
            .status()
            .unwrap();
        assert!(kill.success());
        first.wait();
        // the stub rune it started is still building: the lock stays with it
        let during = tree.run(&[]);
        assert_eq!(during.status.code(), Some(1), "{}", text(&during.stderr));
        assert_eq!(text(&during.stderr), "bundle.sh is already running.\n");
        assert_eq!(
            tree.calls_of("rune").len(),
            1,
            "the refused run built nothing"
        );

        first.release();
        // the orphan finishes its half-built app in the temp folder: a run after it has to clear that
        wait_for(
            &tree
                .bundle_dir()
                .join(".tmp/Arbor.app/Contents/MacOS/arbor-rune"),
        );
        assert_eq!(
            snapshot(&tree.app()),
            old,
            "the kill left the last good app alone"
        );
        assert!(
            tree.bundle_dir().join(".tmp").exists(),
            "a killed run leaves its temp folder"
        );

        // the lock goes when the work does
        let start = Instant::now();
        let next = loop {
            let next = tree.run(&[]);
            if next.status.code() != Some(1) || start.elapsed() > Duration::from_secs(30) {
                break next;
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        assert!(next.status.success(), "{}", text(&next.stderr));
        assert_eq!(tree.app_binary(), "new");
        no_leftovers(&tree);
    }

    #[test]
    fn the_lock_is_the_files_alone_whatever_the_environment_says() {
        let tree = Tree::new("envlock");
        let first = Held::start(&tree);
        let second = tree.run(&[("ARBOR_BUNDLE_LOCKED", "1")]);
        assert_eq!(second.status.code(), Some(1), "{}", text(&second.stderr));
        assert_eq!(text(&second.stderr), "bundle.sh is already running.\n");
        assert_eq!(tree.calls_of("rune").len(), 1);
        drop(first);

        let alone = Tree::new("envlock-alone");
        let out = alone.run(&[("ARBOR_BUNDLE_LOCKED", "1")]);
        assert!(out.status.success(), "{}", text(&out.stderr));
        assert!(alone.bundle_dir().join(".lock").exists());
    }

    #[test]
    fn a_lock_file_that_cannot_be_opened_stops_with_bundle_sh_and_exit_1() {
        let tree = Tree::new("badlock");
        fs::create_dir_all(tree.bundle_dir().join(".lock")).unwrap();
        let out = tree.run(&[]);
        let stderr = text(&out.stderr);
        assert_eq!(out.status.code(), Some(1), "{stderr}");
        // bash says why ("Is a directory"), then the script names its step
        assert!(stderr.contains("Is a directory"), "{stderr}");
        assert!(
            stderr.contains("\nbundle.sh: cannot open the lock file "),
            "{stderr}"
        );
        assert_eq!(tree.calls().len(), 0, "nothing ran");
    }

    /// A child that is killed when the test ends, however it ends.
    struct KillOnDrop(Child);

    impl Drop for KillOnDrop {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    #[test]
    fn a_lock_the_system_refuses_stops_with_bundle_sh_and_exit_1() {
        let tree = Tree::new("nolock");
        fs::create_dir_all(tree.bundle_dir()).unwrap();
        // a pipe takes the open but not a lock; `cat` is the reader that lets the script's open through
        let lock = tree.bundle_dir().join(".lock");
        assert!(Command::new("/usr/bin/mkfifo")
            .arg(&lock)
            .status()
            .unwrap()
            .success());
        let _reader = KillOnDrop(
            Command::new("/bin/cat")
                .arg(&lock)
                .stdout(Stdio::null())
                .spawn()
                .unwrap(),
        );
        let out = tree.run(&[]);
        let stderr = text(&out.stderr);
        assert_eq!(out.status.code(), Some(1), "{stderr}");
        assert!(
            stderr.contains("bundle.sh: cannot lock ") && stderr.contains("lockf exit 73"),
            "{stderr}"
        );
        assert_eq!(tree.calls().len(), 0, "nothing ran");
    }

    #[test]
    fn dropping_a_held_run_stops_the_script_and_the_stub() {
        let tree = Tree::new("drop");
        let held = Held::start(&tree);
        let pids = [held.script_pid(), held.stub_pid()];
        for pid in &pids {
            assert!(alive(pid), "{pid} should be running while held");
        }
        drop(held);
        let start = Instant::now();
        while pids.iter().any(|pid| alive(pid)) {
            assert!(
                start.elapsed() < Duration::from_secs(10),
                "left running: {pids:?}"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn a_stub_nobody_releases_gives_up_by_itself() {
        let tree = Tree::new("giveup");
        let never = tree.base.join("never");
        let started = tree.base.join("started");
        let pids = tree.base.join("script.pid");
        let out = tree.run(&[
            ("STUB_WAIT_FOR", never.to_str().unwrap()),
            ("STUB_STARTED", started.to_str().unwrap()),
            ("STUB_PID_FILE", pids.to_str().unwrap()),
            ("STUB_WAIT_TRIES", "5"),
        ]);
        let stderr = text(&out.stderr);
        assert_eq!(out.status.code(), Some(1), "{stderr}");
        assert!(stderr.contains("stub rune: gave up waiting"), "{stderr}");
    }

    #[test]
    fn a_kill_between_the_two_moves_leaves_the_old_app_aside_and_the_next_run_puts_it_back() {
        let tree = Tree::new("swap");
        let old = tree.seed_old_app();
        let app = tree.app();
        let killed = tree.run(&[("STUB_KILL_ON_MOVE_INTO", app.to_str().unwrap())]);
        assert!(!killed.status.success(), "the stub mv kills the script");
        // what a power cut at that point leaves: no Arbor.app, the old one next to it, the new one in .tmp
        assert!(!app.exists());
        assert_eq!(snapshot(&tree.bundle_dir().join("Arbor.app.old")), old);
        assert!(tree.bundle_dir().join(".tmp/Arbor.app").exists());

        // the next run puts the old app back before anything else, even when it then fails
        let failed = tree.run(&[("STUB_RUNE_FAIL", "1")]);
        assert_eq!(failed.status.code(), Some(1), "{}", text(&failed.stderr));
        assert_eq!(snapshot(&app), old, "the old app is back as Arbor.app");
        no_leftovers(&tree);

        let next = tree.run(&[]);
        assert!(next.status.success(), "{}", text(&next.stderr));
        assert_eq!(tree.app_binary(), "new");
        no_leftovers(&tree);
    }

    /// The awkward paths that can't be a folder name are named here with why; the rest each host a
    /// whole checkout and a build.
    #[test]
    fn awkward_checkout_paths_still_build() {
        let long = "a".repeat(255);
        let cases: Vec<(&str, Result<Vec<&str>, &str>)> = vec![
            ("", Err("an empty string names no folder")),
            (" ", Ok(vec![" "])),
            ("a b/c d.txt", Ok(vec!["a b", "c d.txt"])),
            (
                "./../x",
                Err("its `..` leaves the temp folder, so it can't hold a checkout inside it"),
            ),
            (
                "/abs/path",
                Err("an absolute path is a place, not a folder name to put under the temp folder"),
            ),
            ("~", Ok(vec!["~"])),
            ("x/", Ok(vec!["x"])),
            (".hidden", Ok(vec![".hidden"])),
            ("-rf", Ok(vec!["-rf"])),
            ("a'b\"c", Ok(vec!["a'b\"c"])),
            ("a\nb", Ok(vec!["a\nb"])),
            ("名前.txt", Ok(vec!["名前.txt"])),
            (long.as_str(), Ok(vec![long.as_str()])),
        ];
        let mut built = 0;
        for (value, usable) in cases {
            let parts = match usable {
                Ok(parts) => parts,
                Err(why) => {
                    eprintln!("not a checkout folder: {value:?}: {why}");
                    continue;
                }
            };
            let tree = Tree::in_folder("paths", &parts.join("/"));
            let out = tree.run(&[]);
            assert!(out.status.success(), "{value:?}: {}", text(&out.stderr));
            assert_eq!(tree.app_binary(), "new", "{value:?}");
            let icon = tree.rune.join("app/assets/icon.icns").display().to_string();
            assert!(
                tree.calls_of("rune")[0].contains(&icon),
                "{value:?}: the icon path reaches rune bundle whole"
            );
            let again = tree.run(&[]);
            assert!(again.status.success(), "{value:?}: {}", text(&again.stderr));
            built += 1;
        }
        assert_eq!(built, 10);
    }

    #[test]
    fn rune_bundle_builds_and_packs_in_the_checkouts_target_folder_whatever_cargo_is_told() {
        let tree = Tree::new("targetdir");
        let elsewhere = tree.base.join("elsewhere");
        let out = tree.run(&[("CARGO_TARGET_DIR", elsewhere.to_str().unwrap())]);
        assert!(out.status.success(), "{}", text(&out.stderr));
        let bundle = &tree.calls_of("rune")[0];
        let at = bundle
            .iter()
            .position(|a| a == "--target-dir")
            .expect("--target-dir is given");
        assert_eq!(
            bundle[at + 1],
            tree.rune.join("target").display().to_string()
        );
    }

    #[test]
    fn an_exported_cdpath_changes_nothing() {
        let tree = Tree::new("cdpath");
        // another checkout's rune/scripts sits where CDPATH looks
        let other = tree.base.join("other");
        fs::create_dir_all(other.join("rune/scripts")).unwrap();
        let out = tree
            .command_in(
                &tree.checkout,
                "rune/scripts/bundle.sh",
                &[],
                &[("CDPATH", other.to_str().unwrap())],
            )
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", text(&out.stderr));
        assert_eq!(tree.app_binary(), "new");
        assert_eq!(
            fs::read_dir(other.join("rune")).unwrap().count(),
            1,
            "nothing is written in the other checkout"
        );
        assert!(!other.join("rune/target").exists());
    }

    #[test]
    fn run_through_a_symlink_writes_nothing_and_says_why() {
        let tree = Tree::new("symlink");
        let bin = tree.base.join("bin");
        fs::create_dir_all(&bin).unwrap();
        let link = bin.join("arbor-bundle");
        std::os::unix::fs::symlink(tree.script(), &link).unwrap();
        let before = snapshot(&tree.base);
        let out = tree
            .command_in(&tree.base, link.to_str().unwrap(), &[], &[])
            .output()
            .unwrap();
        let stderr = text(&out.stderr);
        assert_eq!(out.status.code(), Some(1), "{stderr}");
        assert!(
            stderr.starts_with("bundle.sh: this is not a rune/ checkout"),
            "{stderr}"
        );
        assert_eq!(snapshot(&tree.base), before, "nothing was created");
    }

    #[test]
    fn an_app_that_turns_up_during_the_swap_is_left_alone_and_the_run_says_so() {
        let tree = Tree::new("planted");
        tree.seed_old_app();
        let app = tree.app();
        let out = tree.run(&[("STUB_PLANT_AFTER_MOVING_ASIDE", app.to_str().unwrap())]);
        let stderr = text(&out.stderr);
        assert_eq!(out.status.code(), Some(1), "{stderr}");
        assert!(
            stderr.contains("bundle.sh: Arbor.app turned up while the new one was going in"),
            "{stderr}"
        );
        assert!(
            !text(&out.stdout).contains("built"),
            "{}",
            text(&out.stdout)
        );
        assert_eq!(tree.app_binary(), "planted");
        assert!(
            !app.join("Arbor.app").exists(),
            "the new app was nested in the one that turned up"
        );
    }

    /// Awkward text where the script reads text from Cargo.toml: none of it is a version, a Rune URL
    /// or a rev, so each is refused with its own message before anything is installed or built.
    #[test]
    fn awkward_text_in_cargo_toml_is_refused_before_anything_runs() {
        let many = "x".repeat(10_000);
        let values: Vec<(&str, Vec<u8>)> = vec![
            ("empty", b"".to_vec()),
            ("a space", b" ".to_vec()),
            ("a newline", b"a\nb".to_vec()),
            ("a tab", b"tab\there".to_vec()),
            ("a NUL", b"a\0b".to_vec()),
            ("a ZWJ emoji", "👩\u{200d}👩\u{200d}👧".as_bytes().to_vec()),
            ("right-to-left", "אבג".as_bytes().to_vec()),
            ("markup", b"<script>".to_vec()),
            ("sql", b"'; --".to_vec()),
            ("10000 characters", many.into_bytes()),
        ];
        let fields: [(&str, &str, &str); 3] = [
            ("version = \"0.6.3\"", "version = \"{}\"", "cannot read the workspace version"),
            ("git = \"https://github.com/anomalyco/rune\", rev = \"c20a856f\", features = [\"native-file-dialog\", \"woff2\"]", "git = \"https://github.com/anomalyco/rune\", rev = \"{}\", features = [\"native-file-dialog\", \"woff2\"]", "cannot read the Rune rev"),
            ("git = \"https://github.com/anomalyco/rune\", rev = \"c20a856f\", features = [\"native-file-dialog\", \"woff2\"]", "git = \"{}\", rev = \"c20a856f\", features = [\"native-file-dialog\", \"woff2\"]", "cannot read the Rune git URL"),
        ];
        for (from, template, message) in fields {
            for (what, value) in &values {
                let tree = Tree::new("text");
                let mut line = Vec::new();
                let (before, after) = template.split_once("{}").unwrap();
                line.extend_from_slice(before.as_bytes());
                line.extend_from_slice(value);
                line.extend_from_slice(after.as_bytes());
                tree.edit_manifest(from, &line);
                let out = tree.run(&[]);
                let stderr = text(&out.stderr);
                assert_eq!(out.status.code(), Some(1), "{message} / {what}: {stderr}");
                assert!(stderr.contains(message), "{message} / {what}: {stderr}");
                assert!(
                    tree.calls().is_empty(),
                    "{message} / {what}: nothing may run: {:?}",
                    tree.calls()
                );
            }
        }
    }
}
