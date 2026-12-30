use serde_json::{json, Value};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{mpsc, Mutex, MutexGuard};
use std::time::Duration;

// A concurrent fork can briefly inherit an executable copy's writable handle on Linux.
static FIXTURE_LOCK: Mutex<()> = Mutex::new(());
const MAX_NATIVE_BYTES: u64 = 128 * 1024 * 1024;

const NONCE: &str = "0123456789abcdef0123456789abcdef";
const EXE: &str = if cfg!(windows) { "mmcg.exe" } else { "mmcg" };

struct Fixture {
    temp: tempfile::TempDir,
    source: PathBuf,
    package: String,
    _guard: MutexGuard<'static, ()>,
}
impl Fixture {
    fn new() -> Self {
        let guard = FIXTURE_LOCK
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let temp = tempfile::tempdir().unwrap();
        let os = if cfg!(windows) {
            "win32"
        } else if cfg!(target_os = "macos") {
            "darwin"
        } else {
            "linux"
        };
        let arch = if cfg!(target_arch = "x86_64") {
            "x64"
        } else {
            "arm64"
        };
        let suffix = if cfg!(windows) {
            "-msvc"
        } else if cfg!(target_os = "linux") {
            "-gnu"
        } else {
            ""
        };
        let package = format!("@xcraftmind/mmcg-{os}-{arch}{suffix}");
        let source = temp.path().join("package/bin").join(EXE);
        fs::create_dir_all(source.parent().unwrap()).unwrap();
        fs::copy(env!("CARGO_BIN_EXE_mmcg"), &source).unwrap();
        #[cfg(target_os = "linux")]
        if fs::metadata(&source).unwrap().len() > MAX_NATIVE_BYTES {
            let status = Command::new("strip")
                .arg("-S")
                .arg(&source)
                .status()
                .unwrap();
            assert!(
                status.success(),
                "strip -S failed for the native test fixture"
            );
        }
        assert!(
            fs::metadata(&source).unwrap().len() <= MAX_NATIVE_BYTES,
            "native test fixture exceeds the production 128 MiB source cap"
        );
        let fixture = Self {
            temp,
            source,
            package,
            _guard: guard,
        };
        fixture.version("5.1.0");
        fixture
    }
    fn version(&self, version: &str) {
        fs::write(
            self.source
                .parent()
                .unwrap()
                .parent()
                .unwrap()
                .join("package.json"),
            json!({"name":self.package,"version":version}).to_string(),
        )
        .unwrap();
    }
    fn command(&self, executable: &Path) -> Command {
        let mut command = Command::new(executable);
        command
            .env("HOME", self.temp.path())
            .env("USERPROFILE", self.temp.path())
            .env("CODEX_HOME", self.temp.path().join(".codex"))
            .current_dir(self.temp.path());
        command
            .env_remove("MASTERMIND_RUNTIME_KEY")
            .env_remove("MASTERMIND_RUNTIME_NONCE");
        command
    }
    fn prepare_output(&self, version: &str) -> std::process::Output {
        let mut child = self
            .command(&self.source)
            .arg("__runtime_prepare")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(
                json!({"package":self.package,"version":version})
                    .to_string()
                    .as_bytes(),
            )
            .unwrap();
        child.wait_with_output().unwrap()
    }
    fn prepare(&self, version: &str) -> Value {
        let output = self.prepare_output(version);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&output.stdout).unwrap()
    }
    fn start(&self, prepared: &Value) -> Child {
        let mut child = self
            .command(Path::new(prepared["executable"].as_str().unwrap()))
            .arg("serve")
            .arg("--root")
            .arg(self.temp.path())
            .env("MASTERMIND_RUNTIME_KEY", prepared["key"].as_str().unwrap())
            .env("MASTERMIND_RUNTIME_NONCE", NONCE)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let stderr = child.stderr.take().unwrap();
        let (send, receive) = mpsc::channel();
        std::thread::spawn(move || {
            let mut line = String::new();
            let _ = BufReader::new(stderr).read_line(&mut line);
            let _ = send.send(line);
        });
        let result = receive.recv_timeout(Duration::from_secs(10));
        if result.is_err() {
            let _ = child.kill();
            let _ = child.wait();
        }
        assert_eq!(result.unwrap(), format!("MMCG_RUNTIME/1 {NONCE} READY\n"));
        child
    }

    #[cfg(unix)]
    fn worker_command(&self, executable: &Path, action: &str) -> Command {
        let mut command = self.command(executable);
        command.args(["miner", "hooks", "worker", action, "--client", "codex"]);
        command
    }
}

#[cfg(unix)]
struct WorkerCleanup<'a>(&'a Fixture);

#[cfg(unix)]
impl Drop for WorkerCleanup<'_> {
    fn drop(&mut self) {
        let _ = self.0.worker_command(&self.0.source, "stop").output();
    }
}

#[test]
fn preparation_is_immutable_version_bound_and_corruption_is_rejected() {
    let f = Fixture::new();
    let first = f.prepare("5.1.0");
    assert_eq!(first, f.prepare("5.1.0"));
    assert_ne!(Path::new(first["executable"].as_str().unwrap()), f.source);
    f.version("5.1.1");
    let second = f.prepare("5.1.1");
    assert_ne!(first["key"], second["key"]);
    let path = Path::new(second["executable"].as_str().unwrap());
    fs::write(path, b"corrupt").unwrap();
    let rejected = f.prepare_output("5.1.1");
    assert!(!rejected.status.success());
    assert!(String::from_utf8_lossy(&rejected.stderr).contains("digest mismatch"));
}

#[test]
fn sibling_architecture_is_pruned_separately_and_never_admitted() {
    let mut f = Fixture::new();
    let sibling = if cfg!(target_arch = "x86_64") {
        f.package.replace("-x64", "-arm64")
    } else {
        f.package.replace("-arm64", "-x64")
    };
    let mut entries = Vec::new();
    for patch in 0..3 {
        let version = format!("5.1.{patch}");
        f.version(&version);
        let prepared = f.prepare(&version);
        let entry = Path::new(prepared["executable"].as_str().unwrap())
            .parent()
            .unwrap();
        let file = entry.join("metadata.json");
        let mut meta: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
        meta["package"] = json!(sibling);
        meta["created"] = json!(patch);
        let digest = meta["sha256"].as_str().unwrap();
        let key = mmcg::hex::sha256(format!("{sibling}\0{version}\0{digest}"));
        fs::write(file, serde_json::to_vec(&meta).unwrap()).unwrap();
        let destination = entry.with_file_name(key);
        fs::rename(entry, &destination).unwrap();
        entries.push(destination);
    }

    f.prepare("5.1.2");
    f.version("5.1.3");
    let result = f.prepare_output("5.1.3");
    assert!(result.status.success(), "{result:?}");
    assert!(
        !String::from_utf8_lossy(&result.stderr).contains("cleanup incomplete"),
        "{result:?}"
    );
    assert!(!entries[0].exists());
    assert!(entries[1].exists() && entries[2].exists());

    let cached = f
        .command(&entries[2].join(EXE))
        .arg("--version")
        .env("MASTERMIND_RUNTIME_KEY", entries[2].file_name().unwrap())
        .env("MASTERMIND_RUNTIME_NONCE", NONCE)
        .output()
        .unwrap();
    f.package = sibling;
    f.version("5.1.2");
    for output in [cached, f.prepare_output("5.1.2")] {
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("runtime package platform mismatch"),
            "{output:?}"
        );
    }
}

#[test]
fn active_native_lease_survives_pruning_and_process_exit_releases_it() {
    let f = Fixture::new();
    let first = f.prepare("5.1.0");
    let mut active = f.start(&first);
    let result = std::panic::catch_unwind(|| {
        for patch in 1..5 {
            let version = format!("5.1.{patch}");
            f.version(&version);
            f.prepare(&version);
        }
        assert!(Path::new(first["executable"].as_str().unwrap()).exists());
    });
    active.kill().unwrap();
    active.wait().unwrap();
    drop(active);
    result.unwrap();
    let executable = Path::new(first["executable"].as_str().unwrap());
    // Windows can release file locks after the terminated process becomes signaled.
    let lease = fs::File::open(executable.parent().unwrap().join(".lease")).unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        match lease.try_lock() {
            Ok(()) => break,
            Err(std::fs::TryLockError::WouldBlock) => {
                assert!(
                    std::time::Instant::now() < deadline,
                    "terminated process retained its runtime lease"
                );
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(error) => panic!("runtime lease probe failed: {error}"),
        }
    }
    lease.unlock().unwrap();
    drop(lease);
    f.version("5.1.5");
    let prepared = f.prepare_output("5.1.5");
    assert!(
        prepared.status.success(),
        "{}",
        String::from_utf8_lossy(&prepared.stderr)
    );
    assert!(
        !executable.exists(),
        "inactive entry remained after observed lease release; helper stderr: {}",
        String::from_utf8_lossy(&prepared.stderr)
    );
}

#[test]
fn missing_admission_is_nonce_bound_and_has_no_command_output() {
    let f = Fixture::new();
    let output = f
        .command(&f.source)
        .arg("--version")
        .env("MASTERMIND_RUNTIME_KEY", "f".repeat(64))
        .env("MASTERMIND_RUNTIME_NONCE", NONCE)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(75));
    assert!(output.stdout.is_empty());
    assert_eq!(
        String::from_utf8(output.stderr).unwrap(),
        format!("MMCG_RUNTIME/1 {NONCE} RETRY\n")
    );
}

#[test]
fn concurrent_helpers_publish_one_complete_identity() {
    let f = Fixture::new();
    let mut children = Vec::new();
    for _ in 0..4 {
        let mut child = f
            .command(&f.source)
            .arg("__runtime_prepare")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(
                json!({"package":f.package,"version":"5.1.0"})
                    .to_string()
                    .as_bytes(),
            )
            .unwrap();
        children.push(child);
    }
    let mut keys = Vec::new();
    for child in children {
        let output = child.wait_with_output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        keys.push(serde_json::from_slice::<Value>(&output.stdout).unwrap()["key"].clone());
    }
    assert!(keys.iter().all(|key| key == &keys[0]));
}

#[test]
fn linked_cache_root_is_rejected() {
    let f = Fixture::new();
    let parent = f.temp.path().join(".mastermind");
    fs::create_dir(&parent).unwrap();
    let elsewhere = f.temp.path().join("elsewhere");
    fs::create_dir(&elsewhere).unwrap();
    let link = parent.join("runtimes");
    #[cfg(unix)]
    std::os::unix::fs::symlink(&elsewhere, &link).unwrap();
    #[cfg(windows)]
    assert!(Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .arg(&link)
        .arg(&elsewhere)
        .stdout(Stdio::null())
        .status()
        .unwrap()
        .success());
    let output = f.prepare_output("5.1.0");
    assert!(!output.status.success());
    assert!(fs::read_dir(elsewhere).unwrap().next().is_none());
}

#[test]
fn malformed_metadata_and_unsafe_cache_files_are_not_repaired_silently() {
    let f = Fixture::new();
    let prepared = f.prepare("5.1.0");
    let executable = Path::new(prepared["executable"].as_str().unwrap());
    let metadata = executable.parent().unwrap().join("metadata.json");
    fs::write(&metadata, b"{}").unwrap();
    assert!(!f.prepare_output("5.1.0").status.success());
    #[cfg(unix)]
    {
        f.version("5.1.1");
        let prepared = f.prepare("5.1.1");
        let executable = Path::new(prepared["executable"].as_str().unwrap());
        fs::remove_file(executable).unwrap();
        std::os::unix::fs::symlink(&f.source, executable).unwrap();
        assert!(!f.prepare_output("5.1.1").status.success());
    }
}

#[test]
fn hardlinked_cache_executable_is_rejected_without_changing_its_target() {
    let f = Fixture::new();
    let prepared = f.prepare("5.1.0");
    let executable = Path::new(prepared["executable"].as_str().unwrap());
    let target = f.temp.path().join("unrelated-native-copy");
    fs::copy(executable, &target).unwrap();
    let bytes = fs::read(&target).unwrap();
    let modified = fs::metadata(&target).unwrap().modified().unwrap();
    fs::remove_file(executable).unwrap();
    fs::hard_link(&target, executable).unwrap();

    let output = f.prepare_output("5.1.0");
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    let output = f
        .command(executable)
        .arg("--version")
        .env("MASTERMIND_RUNTIME_KEY", prepared["key"].as_str().unwrap())
        .env("MASTERMIND_RUNTIME_NONCE", NONCE)
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert!(!String::from_utf8_lossy(&output.stderr).contains(" READY"));
    assert_eq!(fs::read(&target).unwrap(), bytes);
    assert_eq!(fs::metadata(&target).unwrap().modified().unwrap(), modified);
    assert!(executable.exists());
}

#[test]
fn tombstone_cleanup_preserves_a_republished_runtime_identity() {
    let f = Fixture::new();
    let prepared = f.prepare("5.1.0");
    let executable = Path::new(prepared["executable"].as_str().unwrap());
    let entry = executable.parent().unwrap();
    let tombstone = entry.parent().unwrap().join(format!(".tombstone-{NONCE}"));
    fs::rename(entry, &tombstone).unwrap();
    assert!(!entry.exists());

    assert_eq!(f.prepare("5.1.0"), prepared);
    assert!(!tombstone.exists());
    assert!(executable.exists());
    assert_eq!(f.prepare("5.1.0"), prepared);
    let output = f
        .command(executable)
        .arg("--version")
        .env("MASTERMIND_RUNTIME_KEY", prepared["key"].as_str().unwrap())
        .env("MASTERMIND_RUNTIME_NONCE", NONCE)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(!output.stdout.is_empty());
    assert_eq!(
        String::from_utf8(output.stderr).unwrap(),
        format!("MMCG_RUNTIME/1 {NONCE} READY\n")
    );
}

#[cfg(unix)]
#[test]
fn cached_verification_keeps_runtime_admission_out_of_independent_children() {
    use mmcg::{indexer::Indexer, store::Store};

    let f = Fixture::new();
    let repo = f.temp.path().join("repo");
    fs::create_dir(&repo).unwrap();
    fs::write(repo.join(".gitignore"), ".mastermind/\n").unwrap();
    fs::write(repo.join("service.py"), "def keep():\n    return 1\n").unwrap();
    for args in [
        vec!["init", "-q", "--initial-branch=main"],
        vec!["config", "user.name", "Runtime Test"],
        vec!["config", "user.email", "runtime@example.invalid"],
        vec!["config", "commit.gpgsign", "false"],
        vec!["add", "."],
        vec!["commit", "-q", "-m", "baseline"],
    ] {
        let output = f
            .command(Path::new("/usr/bin/git"))
            .current_dir(&repo)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
    }
    let task = repo.join(".mastermind/tasks/001-runtime");
    fs::create_dir_all(&task).unwrap();
    let script = ".mastermind/tasks/001-runtime/probe.sh";
    fs::write(
        repo.join(script),
        "test \"${MASTERMIND_RUNTIME_KEY+x}\" != x || exit 31\n\
         test \"${MASTERMIND_RUNTIME_NONCE+x}\" != x || exit 32\n\
         test \"$MMCG_TEST_MARKER\" = inherited || exit 33\n\
         test \"${MASTERMIND_VERSION+x}\" != x || exit 34\n\
         test \"${MASTERMIND_PACKAGE+x}\" != x || exit 35\n\
         test \"${MASTERMIND_INSTALL_MODE+x}\" != x || exit 36\n\
         test \"${MASTERMIND_SHARE_DIR+x}\" != x || exit 37\n\
         test \"${MASTERMIND_INSTALLER_JS+x}\" != x || exit 38\n\
         test \"${MASTERMIND_LAUNCHER_JS+x}\" != x || exit 39\n\
         test \"${MASTERMIND_NODE+x}\" != x || exit 40\n\
         test \"$MASTERMIND_WORKFLOW_HOME\" = \"$HOME/workflows\" || exit 41\n\
         exec \"$MMCG_TEST_INDEPENDENT_NATIVE\" --version\n",
    )
    .unwrap();
    let argv = vec!["/bin/sh".to_owned(), script.to_owned()];
    let metadata = json!({
        "mode": "verified", "touches": [{"file": "service.py", "symbols": ["keep"]}],
        "verify": [{"cmd": mmcg::verification_receipts::display_command(&argv),
            "run": {"id": "unit", "argv": argv, "cwd": ".", "timeout_secs": 10,
                "inputs": [script]}}],
    });
    fs::write(
        task.join("spec.md"),
        format!(
            "---\n{}---\n# Runtime fixture\n## Goals\nUpdate the service.\n## Scope\nEdit service.py.\n## Acceptance Criteria\nThe service returns two.\n## Tests Plan\nRun the declared check.\n## Final Verification\nRun the declared command.\n",
            serde_norway::to_string(&metadata).unwrap()
        ),
    )
    .unwrap();
    let index = repo.join(".mastermind/index.db");
    let mut store = Store::open(&index).unwrap();
    let stats = Indexer::new(&repo).index_all(&mut store, false).unwrap();
    assert_eq!(stats.files_failed, 0);
    drop(store);
    let spec = ".mastermind/tasks/001-runtime/spec.md";
    let preflight = f
        .command(&f.source)
        .current_dir(&repo)
        .args([
            "--index",
            index.to_str().unwrap(),
            "run-task",
            spec,
            "--pre-only",
        ])
        .output()
        .unwrap();
    assert!(preflight.status.success(), "{preflight:?}");
    let prepared = f.prepare("5.1.0");
    let output = f
        .command(Path::new(prepared["executable"].as_str().unwrap()))
        .current_dir(&repo)
        .env("MASTERMIND_RUNTIME_KEY", prepared["key"].as_str().unwrap())
        .env("MASTERMIND_RUNTIME_NONCE", NONCE)
        .env("MASTERMIND_VERSION", "5.1.0")
        .env("MASTERMIND_PACKAGE", "@xcraftmind/mastermind")
        .env("MASTERMIND_INSTALL_MODE", "project")
        .env("MASTERMIND_SHARE_DIR", "/parent/share")
        .env("MASTERMIND_INSTALLER_JS", "/parent/bin/install.js")
        .env("MASTERMIND_LAUNCHER_JS", "/parent/bin/mastermind.js")
        .env("MASTERMIND_NODE", "/parent/bin/node")
        .env("MASTERMIND_WORKFLOW_HOME", f.temp.path().join("workflows"))
        .env("MMCG_TEST_MARKER", "inherited")
        .env("MMCG_TEST_INDEPENDENT_NATIVE", &f.source)
        .args(["verification", "run", spec, "--id", "unit", "--json"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        format!("MMCG_RUNTIME/1 {NONCE} READY\n")
    );
    let receipt: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(receipt["status"], "passed");
    assert_eq!(receipt["exit_code"], 0);
}

#[cfg(unix)]
#[test]
fn native_worker_keeps_its_runtime_after_the_starting_parent_exits() {
    let f = Fixture::new();
    let setup = f
        .command(&f.source)
        .args(["miner", "hooks", "setup", "--client", "codex", "--write"])
        .output()
        .unwrap();
    assert!(setup.status.success(), "{setup:?}");
    let prepared = f.prepare("5.1.0");
    let executable = Path::new(prepared["executable"].as_str().unwrap());
    let _cleanup = WorkerCleanup(&f);
    let parent = f
        .worker_command(executable, "start")
        .arg("--processor")
        .arg(&f.source)
        .args(["--max-runtime", "120"])
        .env("MASTERMIND_RUNTIME_KEY", prepared["key"].as_str().unwrap())
        .env("MASTERMIND_RUNTIME_NONCE", NONCE)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let parent_id = parent.id();
    let output = parent.wait_with_output().unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        String::from_utf8(output.stderr).unwrap(),
        format!("MMCG_RUNTIME/1 {NONCE} READY\n")
    );
    let started: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(started["status"], "running");
    assert_eq!(started["owner"], "held");
    assert_ne!(
        started["run"]["pid"].as_u64().unwrap(),
        u64::from(parent_id)
    );
    let lease = fs::File::open(executable.parent().unwrap().join(".lease")).unwrap();
    assert!(matches!(
        lease.try_lock(),
        Err(std::fs::TryLockError::WouldBlock)
    ));

    for patch in 1..5 {
        let version = format!("5.1.{patch}");
        f.version(&version);
        f.prepare(&version);
    }
    assert!(executable.exists());
    let output = f.worker_command(&f.source, "status").output().unwrap();
    assert!(output.status.success(), "{output:?}");
    let status: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(status["owner"], "held");
    assert_eq!(status["run"]["run_id"], started["run"]["run_id"]);
    assert_eq!(status["run"]["attempts"], 0);

    let output = f.worker_command(&f.source, "stop").output().unwrap();
    assert!(output.status.success(), "{output:?}");
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        match lease.try_lock() {
            Ok(()) => break,
            Err(std::fs::TryLockError::WouldBlock) => {
                assert!(
                    std::time::Instant::now() < deadline,
                    "worker retained runtime lease"
                );
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(error) => panic!("runtime lease failed: {error}"),
        }
    }
    lease.unlock().unwrap();
    drop(lease);
    f.version("5.1.5");
    f.prepare("5.1.5");
    assert!(!executable.exists());
}

#[test]
fn cleanup_preserves_unrecognized_or_linked_scratch_entries() {
    let f = Fixture::new();
    f.prepare("5.1.0");
    let root = f.temp.path().join(".mastermind/runtimes/v1");
    let unknown = root.join(".staging-user-data");
    fs::create_dir(&unknown).unwrap();
    fs::write(unknown.join("keep"), b"user data").unwrap();
    let output = f.prepare_output("5.1.0");
    assert!(output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("cleanup incomplete"));
    assert_eq!(fs::read(unknown.join("keep")).unwrap(), b"user data");
}

#[cfg(unix)]
#[test]
fn writable_home_is_rejected_before_creating_runtime_state() {
    use std::os::unix::fs::PermissionsExt;
    let fixture = Fixture::new();
    fs::set_permissions(fixture.temp.path(), fs::Permissions::from_mode(0o777)).unwrap();
    let output = fixture.prepare_output("5.1.0");
    fs::set_permissions(fixture.temp.path(), fs::Permissions::from_mode(0o700)).unwrap();
    assert!(!output.status.success());
    assert!(!fixture.temp.path().join(".mastermind").exists());
}

#[cfg(target_os = "macos")]
#[test]
fn macos_extended_write_acl_is_rejected_but_default_deny_acl_is_allowed() {
    let fixture = Fixture::new();
    for (acl, allowed) in [
        (
            "everyone allow add_file,add_subdirectory,delete_child",
            false,
        ),
        ("everyone deny delete", true),
    ] {
        assert!(Command::new("/bin/chmod")
            .args(["+a", acl])
            .arg(fixture.temp.path())
            .status()
            .unwrap()
            .success());
        let output = fixture.prepare_output("5.1.0");
        assert!(Command::new("/bin/chmod")
            .args(["-a#", "0"])
            .arg(fixture.temp.path())
            .status()
            .unwrap()
            .success());
        assert_eq!(
            output.status.success(),
            allowed,
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

#[cfg(unix)]
#[test]
fn private_home_below_a_writable_parent_requires_sticky_protection() {
    use std::os::unix::fs::PermissionsExt;
    let fixture = Fixture::new();
    let parent = fixture.temp.path().join("shared");
    let home = parent.join("home");
    fs::create_dir_all(&home).unwrap();
    fs::set_permissions(&home, fs::Permissions::from_mode(0o700)).unwrap();
    for (mode, allowed) in [(0o777, false), (0o1777, true)] {
        fs::set_permissions(&parent, fs::Permissions::from_mode(mode)).unwrap();
        let mut child = fixture
            .command(&fixture.source)
            .arg("__runtime_prepare")
            .env("HOME", &home)
            .env("USERPROFILE", &home)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(
                json!({"package":fixture.package,"version":"5.1.0"})
                    .to_string()
                    .as_bytes(),
            )
            .unwrap();
        let output = child.wait_with_output().unwrap();
        assert_eq!(
            output.status.success(),
            allowed,
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

#[cfg(windows)]
#[test]
fn writable_runtime_directory_acl_is_rejected_without_repair() {
    let fixture = Fixture::new();
    let prepared = fixture.prepare("5.1.0");
    let executable = Path::new(prepared["executable"].as_str().unwrap());
    let entry = executable.parent().unwrap();
    let grant = Command::new("icacls")
        .arg(entry)
        .args(["/grant", "*S-1-1-0:(W)"])
        .output()
        .unwrap();
    assert!(grant.status.success(), "{grant:?}");
    let acl = || {
        let output = Command::new("icacls").arg(entry).output().unwrap();
        assert!(output.status.success(), "{output:?}");
        output.stdout
    };
    let before = acl();
    let preparation = fixture.prepare_output("5.1.0");
    assert!(!preparation.status.success());
    assert!(preparation.stdout.is_empty());
    assert!(String::from_utf8_lossy(&preparation.stderr)
        .contains("runtime cache DACL grants another principal write or delete access"));
    let admission = fixture
        .command(executable)
        .arg("--version")
        .env("MASTERMIND_RUNTIME_KEY", prepared["key"].as_str().unwrap())
        .env("MASTERMIND_RUNTIME_NONCE", NONCE)
        .output()
        .unwrap();
    assert!(!admission.status.success());
    assert!(admission.stdout.is_empty());
    assert!(String::from_utf8_lossy(&admission.stderr)
        .contains("runtime cache DACL grants another principal write or delete access"));
    assert!(!String::from_utf8_lossy(&admission.stderr).contains(" READY"));
    assert_eq!(acl(), before);
    assert!(executable.exists());
}
