//! Public CLI evidence for observed verification, including real child processes.

#[cfg(unix)]
#[path = "../src/test_executable.rs"]
mod test_executable;

#[cfg(unix)]
mod unix {
    use crate::test_executable::write_executable;
    use mmcg::{indexer::Indexer, store::Store};
    use serde_json::{json, Value};
    use sha2::{Digest, Sha256};
    use std::fs;
    use std::os::unix::fs::{symlink, PermissionsExt};
    use std::path::{Path, PathBuf};
    use std::process::{Child, Command, Output, Stdio};
    use std::time::{Duration, Instant};

    const SPEC: &str = ".mastermind/tasks/001-receipts/spec.md";
    const REPORT: &str = ".mastermind/tasks/001-receipts/executor-report.md";
    const RECEIPT: &str = ".mastermind/tasks/001-receipts/verification/unit.json";
    const FAILURE_LOG: &str = ".mastermind/tasks/001-receipts/verification/unit.failure.log";
    const STATE: &str = ".mastermind/tasks/001-receipts/state.json";
    const HISTORY: &str = ".mastermind/tasks/001-receipts/history-review.md";
    const PROBE: &str = r##"#!/bin/sh
case "$1" in
  success) printf 'proof\n'; printf run > .mastermind/ran ;;
  fail) printf 'failed\n' >&2; exit 7 ;;
  diagnostic) printf 'test parser ... FAILED\n'; printf 'token=synthetic-fixture-only\nwrong result\n' >&2; exit 7 ;;
  fail-changing) printf 'changed\n' > service.py; printf 'inconsistent\n'; exit 7 ;;
  switch) if test -f .mastermind/block; then sleep 30 & printf '%s' "$!" > .mastermind/child; printf '%s' "$$" > .mastermind/started; wait; fi; if test -f .mastermind/fail; then exit 7; fi; printf 'proof\n' ;;
  args) shift; printf '%s\n' "$@" ;;
  sleep) sleep 30 & child=$!; printf '%s' "$child" > .mastermind/child; printf '%s' "$$" > .mastermind/started; wait ;;
  background) sleep 30 > /dev/null 2>&1 & printf '%s' "$!" > .mastermind/child; exit 0 ;;
  output) exec /usr/bin/yes output ;;
  change) printf 'def keep():\n    return 9\n' > service.py ;;
  *) exit 8 ;;
esac
"##;

    struct Fixture {
        directory: tempfile::TempDir,
        command: String,
    }

    impl Fixture {
        fn new(mode: &str, timeout: u64) -> Self {
            Self::with_argv(
                vec!["./.mastermind/probe.sh".into(), mode.into()],
                ".",
                timeout,
            )
        }

        fn with_argv(argv: Vec<String>, cwd: &str, timeout: u64) -> Self {
            let directory = tempfile::tempdir().unwrap();
            let root = directory.path();
            fs::create_dir_all(root.join(".mastermind/home")).unwrap();
            fs::create_dir_all(root.join(SPEC).parent().unwrap()).unwrap();
            fs::create_dir(root.join("sub")).unwrap();
            fs::write(root.join("sub/README.md"), "dependency\n").unwrap();
            fs::write(root.join(".gitignore"), ".mastermind/\n").unwrap();
            fs::write(root.join("service.py"), "def keep():\n    return 1\n").unwrap();
            for args in [
                vec!["init", "-q", "--initial-branch=main"],
                vec!["config", "user.name", "Receipt Test"],
                vec!["config", "user.email", "receipt@example.invalid"],
                vec!["config", "commit.gpgsign", "false"],
                vec!["add", "."],
                vec!["commit", "-q", "-m", "baseline"],
                vec!["tag", "baseline"],
            ] {
                let output = Self::git_command(root).args(args).output().unwrap();
                assert!(output.status.success(), "{output:?}");
            }
            write_executable(root.join(".mastermind/probe.sh"), PROBE);
            let command = mmcg::verification_receipts::display_command(&argv);
            let metadata = json!({
                "mode": "verified", "touches": [{"file": "service.py", "symbols": ["keep"]}],
                "verify": [{"cmd": command, "run": {"id": "unit", "argv": argv, "cwd": cwd, "timeout_secs": timeout}}],
            });
            fs::write(root.join(SPEC), format!(
                "---\n{}---\n# Receipt fixture\n## Goals\nUpdate the service.\n## Scope\nEdit service.py.\n## Acceptance Criteria\nThe service returns two.\n## Tests Plan\nRun the declared check.\n## Final Verification\nRun the declared command.\n",
                serde_norway::to_string(&metadata).unwrap()
            )).unwrap();
            let fixture = Self { directory, command };
            fixture.refresh();
            fixture
        }

        fn root(&self) -> &Path {
            self.directory.path()
        }
        fn path(&self, path: &str) -> PathBuf {
            self.root().join(path)
        }
        fn git_command(root: &Path) -> Command {
            let mut command = Command::new("/usr/bin/git");
            command
                .current_dir(root)
                .env_clear()
                .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
                .env("HOME", root.join(".mastermind/home"))
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null");
            command
        }
        fn cli(&self, args: &[&str]) -> Command {
            let mut command = Command::new(env!("CARGO_BIN_EXE_mmcg"));
            command
                .current_dir(self.root())
                .env_clear()
                .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
                .env("HOME", self.path(".mastermind/home"))
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("MMCG_GIT_TIMEOUT_MS", "20000")
                .args(["--index", ".mastermind/index.db"])
                .args(args);
            command
        }
        fn run(&self, args: &[&str]) -> Output {
            self.cli(args).output().unwrap()
        }
        fn refresh(&self) {
            let mut store = Store::open(self.path(".mastermind/index.db")).unwrap();
            let stats = Indexer::new(self.root())
                .index_all(&mut store, false)
                .unwrap();
            assert_eq!(stats.files_failed, 0);
        }
        fn preflight(&self) {
            let pre = self.run(&["run-task", SPEC, "--pre-only"]);
            assert!(pre.status.success(), "{pre:?}");
        }
        fn prepare(&self) {
            self.preflight();
            fs::write(self.path("service.py"), "def keep():\n    return 2\n").unwrap();
            self.refresh();
        }
        fn verify(&self) -> (Output, Value) {
            self.verify_with(&[])
        }
        fn verify_with(&self, options: &[&str]) -> (Output, Value) {
            let output = self
                .cli(&["verification", "run", SPEC, "--id", "unit", "--json"])
                .args(options)
                .output()
                .unwrap();
            let receipt = serde_json::from_slice(&output.stdout)
                .unwrap_or_else(|error| panic!("{error}: {output:?}"));
            (output, receipt)
        }
        fn write_report(&self) {
            fs::write(self.path(REPORT), json!({
                "schema_version": 1, "spec": SPEC, "status": "complete", "phases": [],
                "files_modified": ["service.py"], "claims": [], "defects": [],
                "verifications": [{"cmd": self.command, "result": "pass", "observed": {"exit_code": 0}}],
            }).to_string()).unwrap();
        }
        fn post(&self) -> Output {
            self.run(&["run-task", SPEC, "--post-only"])
        }
        fn state(&self) -> Value {
            serde_json::from_slice(&fs::read(self.path(STATE)).unwrap()).unwrap()
        }
        fn resolve_history_review(&self) {
            let review = fs::read_to_string(self.path(HISTORY)).unwrap();
            fs::write(
                self.path(HISTORY),
                review
                    .replace("**Context:** pending", "**Context:** not applicable")
                    .replace("**Lesson:** pending", "**Lesson:** not applicable")
                    .replace(
                        "**Reason:** semantic review required",
                        "**Reason:** this fixture changes no durable project knowledge",
                    ),
            )
            .unwrap();
        }
        fn audit(&self) -> (Output, Value) {
            self.refresh();
            let output = self.run(&[
                "audit-spec",
                SPEC,
                "--since",
                "baseline",
                "--executor-report",
                REPORT,
                "--json",
            ]);
            let report: Value = serde_json::from_slice(&output.stdout)
                .unwrap_or_else(|error| panic!("{error}: {output:?}"));
            (output, report)
        }
        fn spawn_verification(&self) -> Child {
            self.cli(&["verification", "run", SPEC, "--id", "unit", "--json"])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap()
        }
        fn await_started(&self) {
            let deadline = Instant::now() + Duration::from_secs(10);
            while !self.path(".mastermind/started").exists() {
                assert!(
                    Instant::now() < deadline,
                    "runner did not reach the fixture process"
                );
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    }

    fn assert_receipt_broken(fixture: &Fixture) {
        let (output, report) = fixture.audit();
        assert!(!output.status.success(), "{output:?}");
        assert_eq!(report["verdict"], "broken", "{report}");
        assert!(
            report["findings"]
                .as_array()
                .unwrap()
                .iter()
                .any(
                    |finding| finding["kind"] == "verification_requirement_unmet"
                        && finding["cmd"] == "observed verification receipts"
                ),
            "{report}"
        );
    }

    fn no_running_process(pid: i32) {
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let output = Command::new("/bin/ps")
                .args(["-p", &pid.to_string(), "-o", "stat="])
                .output()
                .unwrap();
            let state = String::from_utf8_lossy(&output.stdout);
            if !output.status.success() || state.trim().is_empty() || state.trim().starts_with('Z')
            {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "process {pid} remains running: {state}"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn observed_success_requires_a_real_run_and_is_bound_into_history_review() {
        let fixture = Fixture::new("success", 10);
        fixture.prepare();
        assert!(
            !fixture.path(REPORT).exists(),
            "runner must not require or create the executor report"
        );
        let (output, receipt) = fixture.verify();
        assert!(output.status.success(), "{output:?}");
        assert_eq!(receipt["status"], "passed");
        assert_eq!(receipt["exit_code"], 0);
        assert_eq!(receipt["provenance"], "local_runner_unsigned");
        assert_eq!(receipt["snapshot_before"], receipt["snapshot_after"]);
        assert!(fixture.path(".mastermind/ran").exists());
        assert_eq!(
            fs::metadata(fixture.path(RECEIPT))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        fixture.write_report();
        let post = fixture.post();
        assert!(post.status.success(), "{post:?}");
        assert_eq!(fixture.state()["status"], "history_review_required");
        let (output, receipt) = fixture.verify();
        assert!(output.status.success(), "{output:?}");
        assert_eq!(receipt["attempt"], 2);
        let resumed = fixture.run(&["run-task", SPEC]);
        assert!(
            !resumed.status.success(),
            "a changed receipt must require new audit: {resumed:?}"
        );
        assert_eq!(fixture.state()["status"], "audit_required");
    }

    #[test]
    fn committed_removal_stops_verification_before_spawn_and_revokes_success() {
        let fixture = Fixture::new("success", 10);
        fixture.prepare();
        assert!(fixture.verify().0.status.success());
        fs::remove_file(fixture.path(".mastermind/ran")).unwrap();
        fs::write(fixture.path("service.py"), "def other(): pass\n").unwrap();
        fs::write(fixture.path("moved.py"), "def keep(): return 2\n").unwrap();
        let commit = Fixture::git_command(fixture.root())
            .args(["commit", "-qam", "Move keep out of the service"])
            .output()
            .unwrap();
        assert!(commit.status.success(), "{commit:?}");

        let (output, receipt) = fixture.verify();
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        assert!(!fixture.path(".mastermind/ran").exists());
        assert_eq!(receipt["status"], "unavailable");
        assert_eq!(receipt["attempt"], 2);
        assert!(receipt["exit_code"].is_null());
        let reason = receipt["reason"].as_str().unwrap();
        for expected in ["removed_symbol_not_acknowledged", "keep", "service.py"] {
            assert!(reason.contains(expected), "{reason}");
        }
        let stored: Value =
            serde_json::from_slice(&fs::read(fixture.path(RECEIPT)).unwrap()).unwrap();
        assert_eq!(stored, receipt);
    }

    #[test]
    fn verification_checks_the_acknowledged_baseline_signature_before_launch() {
        for (signature, allowed) in [("def keep()", true), ("def keep(flag)", false)] {
            let fixture = Fixture::new("success", 10);
            let spec = fs::read_to_string(fixture.path(SPEC)).unwrap();
            let header = format!(
                "---\nbreaking_changes:\n  removed_symbols:\n    - name: keep\n      file: service.py\n      signature: '{signature}'\n"
            );
            fs::write(fixture.path(SPEC), spec.replacen("---\n", &header, 1)).unwrap();
            fixture.preflight();
            fs::write(fixture.path("service.py"), "def other(): pass\n").unwrap();
            let (output, receipt) = fixture.verify();
            assert_eq!(output.status.success(), allowed, "{receipt}");
            assert_eq!(fixture.path(".mastermind/ran").exists(), allowed);
            if !allowed {
                assert!(
                    receipt["reason"]
                        .as_str()
                        .unwrap()
                        .contains("signature_mismatch"),
                    "{receipt}"
                );
            }
        }
    }

    #[test]
    fn verification_allows_an_intact_file_move_without_acknowledgements() {
        let fixture = Fixture::new("success", 10);
        fixture.preflight();
        fs::rename(fixture.path("service.py"), fixture.path("moved.py")).unwrap();
        let (output, receipt) = fixture.verify();
        assert!(output.status.success(), "{receipt}");
        assert!(fixture.path(".mastermind/ran").exists());
    }

    #[test]
    fn a_tracked_source_link_cannot_supply_a_removed_declaration() {
        let fixture = Fixture::new("success", 10);
        fixture.preflight();
        fs::rename(fixture.path("service.py"), fixture.path("source.txt")).unwrap();
        symlink("source.txt", fixture.path("service.py")).unwrap();
        let staged = Fixture::git_command(fixture.root())
            .args(["add", "service.py", "source.txt"])
            .output()
            .unwrap();
        assert!(staged.status.success(), "{staged:?}");

        let (output, receipt) = fixture.verify();
        assert_eq!(output.status.code(), Some(1), "{receipt}");
        assert!(!fixture.path(".mastermind/ran").exists());
        let reason = receipt["reason"].as_str().unwrap();
        assert!(
            reason.contains("removed_symbol_not_acknowledged"),
            "{reason}"
        );
        assert!(reason.contains("service.py"), "{reason}");
    }

    #[test]
    fn verification_compares_prior_edits_with_the_approved_copy() {
        let fixture = Fixture::new("success", 10);
        fs::write(
            fixture.path("service.py"),
            "def keep(): pass\ndef earlier(): pass\n",
        )
        .unwrap();
        let commit = Fixture::git_command(fixture.root())
            .args(["commit", "-qam", "Add the original helper"])
            .output()
            .unwrap();
        assert!(commit.status.success(), "{commit:?}");
        fs::write(
            fixture.path("service.py"),
            "def keep(): pass\ndef local(): pass\n",
        )
        .unwrap();
        fixture.refresh();
        fixture.preflight();
        assert!(fixture.verify().0.status.success());
        fs::remove_file(fixture.path(".mastermind/ran")).unwrap();
        fs::write(fixture.path("service.py"), "def keep():\n    return 1\n").unwrap();
        let output = fixture.run(&["verification", "run", SPEC, "--id", "unit"]);
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        assert!(!fixture.path(".mastermind/ran").exists());
        let text = String::from_utf8(output.stdout).unwrap();
        assert!(
            text.contains("removed_symbol_not_acknowledged") && text.contains("local"),
            "{text}"
        );
    }

    #[test]
    fn an_absolute_spec_through_a_linked_root_alias_is_the_same_task() {
        let fixture = Fixture::new("success", 10);
        let aliases = tempfile::tempdir().unwrap();
        let alias = aliases.path().join("repo");
        symlink(fixture.root(), &alias).unwrap();
        let spec = alias.join(SPEC);
        let spec = spec.to_str().unwrap();
        let pre = fixture.run(&["run-task", spec, "--pre-only"]);
        assert!(pre.status.success(), "{pre:?}");
        assert!(fixture.path(STATE).exists());
        let output = fixture.run(&["verification", "run", spec, "--id", "unit", "--json"]);
        assert!(output.status.success(), "{output:?}");
        assert!(fixture.path(RECEIPT).exists());
    }

    #[test]
    fn missing_receipt_cannot_fall_back_to_report_and_audits_never_execute() {
        let fixture = Fixture::new("success", 10);
        fixture.prepare();
        fixture.write_report();
        assert_receipt_broken(&fixture);
        assert!(!fixture.post().status.success());
        assert!(!fixture.path(".mastermind/ran").exists());
        let output = fixture.run(&["verify-spec", SPEC]);
        assert!(output.status.success(), "{output:?}");
        assert!(!fixture.path(".mastermind/ran").exists());
    }

    fn assert_stale_receipt_cannot_finish_history(change: &str) {
        let executable_directory = tempfile::tempdir().unwrap();
        let executable = executable_directory.path().join("probe.sh");
        write_executable(&executable, PROBE);
        let fixture = Fixture::with_argv(
            vec![executable.to_str().unwrap().into(), "success".into()],
            ".",
            10,
        );
        fixture.prepare();
        assert!(fixture.verify().0.status.success());
        fixture.write_report();
        let post = fixture.post();
        assert!(post.status.success(), "{post:?}");
        assert_eq!(fixture.state()["status"], "history_review_required");
        let receipt = fs::read(fixture.path(RECEIPT)).unwrap();
        match change {
            "executable" => write_executable(&executable, format!("{PROBE}\n# changed tool\n")),
            "hidden_dependency" => {
                let output = Fixture::git_command(fixture.root())
                    .args(["update-index", "--assume-unchanged", "sub/README.md"])
                    .output()
                    .unwrap();
                assert!(output.status.success(), "{output:?}");
                fs::write(fixture.path("sub/README.md"), "changed hidden dependency\n").unwrap();
            }
            _ => unreachable!(),
        }
        fixture.resolve_history_review();
        let resumed = fixture.run(&["run-task", SPEC]);
        assert!(!resumed.status.success(), "{change}: {resumed:?}");
        assert_eq!(fixture.state()["status"], "audit_required", "{change}");
        assert_eq!(fs::read(fixture.path(RECEIPT)).unwrap(), receipt);
    }

    #[test]
    fn changed_external_executable_cannot_close_pending_history_review() {
        assert_stale_receipt_cannot_finish_history("executable");
    }

    #[test]
    fn changed_assume_unchanged_dependency_cannot_close_pending_history_review() {
        assert_stale_receipt_cannot_finish_history("hidden_dependency");
    }

    #[test]
    fn late_external_executable_change_cannot_close_legacy_repeated_postflight() {
        for mutate in [false, true] {
            let harness = tempfile::tempdir().unwrap();
            let executable = harness.path().join("probe.sh");
            write_executable(&executable, PROBE);
            let fixture = Fixture::with_argv(
                vec![executable.to_str().unwrap().into(), "success".into()],
                ".",
                10,
            );
            fixture.prepare();
            assert!(fixture.verify().0.status.success());
            fixture.write_report();
            let post = fixture.post();
            assert!(post.status.success(), "{post:?}");
            assert_eq!(fixture.state()["status"], "history_review_required");
            assert_eq!(fixture.state()["semantic_review_required"], false);
            fixture.resolve_history_review();
            let before = fixture.state();
            let receipt = fs::read(fixture.path(RECEIPT)).unwrap();
            let history = fs::read(fixture.path(HISTORY)).unwrap();
            let wrapper = harness.path().join("git");
            write_executable(
                &wrapper,
                r#"#!/bin/sh
set -eu
if test "$#" -ge 4 && test "$1" = -c &&
   test "$2" = core.fsmonitor=false && test "$3" = diff && test "$4" = --stat; then
  /bin/cp "$MMCG_LATE_POST_RECEIPT" "$MMCG_LATE_POST_HARNESS/receipt-at-release"
  /bin/cp "$MMCG_LATE_POST_HISTORY" "$MMCG_LATE_POST_HARNESS/history-at-release"
  printf 'release-stat\n' >> "$MMCG_LATE_POST_HARNESS/release-seen"
  if test "$MMCG_LATE_POST_MUTATE" = 1; then
    printf '\n# External tool changed after the audit.\n' >> "$MMCG_LATE_POST_EXECUTABLE"
    printf mutated > "$MMCG_LATE_POST_HARNESS/mutated"
  fi
fi
exec /usr/bin/git "$@"
"#,
            );
            // Release notes are computed after observed checks have been
            // audited. The wrapper changes only the external executable at
            // that seam, leaving the successful receipt and Markdown intact.
            let output = fixture
                .cli(&["run-task", SPEC, "--post-only"])
                .env(
                    "PATH",
                    format!("{}:/usr/bin:/bin:/usr/sbin:/sbin", harness.path().display()),
                )
                .env("MMCG_LATE_POST_HARNESS", harness.path())
                .env("MMCG_LATE_POST_RECEIPT", fixture.path(RECEIPT))
                .env("MMCG_LATE_POST_HISTORY", fixture.path(HISTORY))
                .env("MMCG_LATE_POST_EXECUTABLE", &executable)
                .env("MMCG_LATE_POST_MUTATE", if mutate { "1" } else { "0" })
                .output()
                .unwrap();
            assert_eq!(
                fs::read_to_string(harness.path().join("release-seen")).unwrap(),
                "release-stat\n"
            );
            assert_eq!(
                fs::read(harness.path().join("receipt-at-release")).unwrap(),
                receipt
            );
            assert_eq!(
                fs::read(harness.path().join("history-at-release")).unwrap(),
                history
            );
            assert_eq!(fs::read(fixture.path(RECEIPT)).unwrap(), receipt);
            assert_eq!(fixture.state()["iteration"], before["iteration"]);
            assert_eq!(fixture.state()["baseline_ref"], before["baseline_ref"]);
            assert_eq!(harness.path().join("mutated").exists(), mutate);
            if mutate {
                assert_ne!(fs::read(&executable).unwrap(), PROBE.as_bytes());
                assert!(
                    !output.status.success(),
                    "late executable mutation must stop completion: {output:?}"
                );
                assert_ne!(fixture.state()["status"], "learned");
            } else {
                assert_eq!(fs::read(&executable).unwrap(), PROBE.as_bytes());
                assert!(
                    output.status.success(),
                    "unchanged legacy re-audit must complete: {output:?}"
                );
                assert_eq!(fixture.state()["status"], "learned");
            }
        }
    }

    #[test]
    fn current_receipt_can_complete_history_and_completed_status_remains_historical() {
        let fixture = Fixture::new("success", 10);
        fixture.prepare();
        assert!(fixture.verify().0.status.success());
        fixture.write_report();
        assert!(fixture.post().status.success());
        fixture.resolve_history_review();
        let resumed = fixture.run(&["run-task", SPEC]);
        assert!(resumed.status.success(), "{resumed:?}");
        assert_eq!(fixture.state()["status"], "learned");

        write_executable(fixture.path(".mastermind/probe.sh"), "#!/bin/sh\nexit 7\n");
        let historical = fixture.run(&["run-task", SPEC]);
        assert!(historical.status.success(), "{historical:?}");
        assert_eq!(fixture.state()["status"], "learned");
        assert!(!fixture.post().status.success());
        assert_ne!(fixture.state()["status"], "learned");
    }

    #[test]
    fn observed_failure_overrules_reported_pass_and_revokes_a_previous_success() {
        let fixture = Fixture::new("switch", 10);
        fixture.prepare();
        assert!(fixture.verify().0.status.success());
        fixture.write_report();
        fs::write(fixture.path(".mastermind/fail"), "fail").unwrap();
        let (output, receipt) = fixture.verify();
        assert!(!output.status.success());
        assert_eq!(receipt["status"], "failed");
        assert_eq!(receipt["exit_code"], 7);
        assert_eq!(receipt["attempt"], 2);
        assert_receipt_broken(&fixture);
        assert!(!fixture.post().status.success());
    }

    #[test]
    fn failure_log_is_private_opt_in_and_keeps_raw_streams_out_of_evidence() {
        let fixture = Fixture::new("diagnostic", 10);
        fixture.prepare();
        let path = fixture.path(FAILURE_LOG);
        let (_, default) = fixture.verify();
        assert_eq!(default["status"], "failed");
        assert!(!path.exists());

        let (output, receipt) = fixture.verify_with(&["--failure-log"]);
        assert_eq!(output.status.code(), Some(1));
        assert_eq!(receipt["status"], "failed");
        assert_eq!(receipt["exit_code"], 7);
        assert_eq!(receipt["stdout"], default["stdout"]);
        assert_eq!(receipt["stderr"], default["stderr"]);
        assert_eq!(
            receipt["stderr"]["sha256"],
            mmcg::hex::sha256(b"token=synthetic-fixture-only\nwrong result\n")
        );
        assert!(String::from_utf8_lossy(&output.stderr).contains(FAILURE_LOG));
        for bytes in [
            output.stdout,
            output.stderr,
            fs::read(fixture.path(RECEIPT)).unwrap(),
        ] {
            let text = String::from_utf8(bytes).unwrap();
            for content in ["test parser", "wrong result", "synthetic-fixture-only"] {
                assert!(!text.contains(content));
            }
        }
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("test parser ... FAILED"));
        assert!(text.contains("wrong result"));
        assert!(text.contains("[redacted]"));
        assert!(!text.contains("synthetic-fixture-only"));

        fs::remove_file(fixture.path(".mastermind/probe.sh")).unwrap();
        let (_, blocked) = fixture.verify();
        assert!(blocked["exit_code"].is_null());
        assert!(!path.exists());
    }

    #[test]
    fn failure_log_tracks_only_the_current_final_failure() {
        let fixture = Fixture::new("switch", 10);
        fixture.prepare();
        let path = fixture.path(FAILURE_LOG);
        fs::write(fixture.path(".mastermind/fail"), "fail").unwrap();
        let (_, failed) = fixture.verify_with(&["--failure-log"]);
        assert_eq!(failed["status"], "failed");
        assert!(path.exists());
        fs::remove_file(fixture.path(".mastermind/fail")).unwrap();
        assert!(fixture.verify_with(&["--failure-log"]).0.status.success());
        assert!(!path.exists());

        let changed = Fixture::new("fail-changing", 10);
        changed.prepare();
        let (_, receipt) = changed.verify_with(&["--failure-log"]);
        assert_eq!(receipt["exit_code"], 7);
        assert_eq!(receipt["status"], "input_changed");
        assert!(!changed.path(FAILURE_LOG).exists());
    }

    #[test]
    fn failure_log_refuses_unowned_or_linked_files_and_preserves_the_failure() {
        let fixture = Fixture::new("fail", 10);
        fixture.prepare();
        let path = fixture.path(FAILURE_LOG);
        fixture.verify_with(&["--failure-log"]);
        fs::write(&path, "original").unwrap();
        let (output, receipt) = fixture.verify_with(&["--failure-log"]);
        assert_eq!(receipt["exit_code"], 7);
        assert!(String::from_utf8_lossy(&output.stderr).contains("warning"));
        assert_eq!(fs::read_to_string(&path).unwrap(), "original");
        fs::remove_file(&path).unwrap();
        let target = fixture.path(".mastermind/unrelated");
        fs::write(&target, "untouched").unwrap();
        symlink(&target, &path).unwrap();
        let (output, receipt) = fixture.verify_with(&["--failure-log"]);
        assert_eq!(receipt["status"], "failed");
        assert!(String::from_utf8_lossy(&output.stderr).contains("warning"));
        assert!(path.is_symlink());
        assert_eq!(fs::read_to_string(target).unwrap(), "untouched");
    }

    #[test]
    fn failure_log_requires_git_to_ignore_the_destination() {
        let fixture = Fixture::new("fail", 10);
        fs::write(
            fixture.path(".gitignore"),
            ".mastermind/**\n!.mastermind/**/\n!.mastermind/**/unit.failure.log\n",
        )
        .unwrap();
        fixture.prepare();
        let (output, receipt) = fixture.verify_with(&["--failure-log"]);
        assert_eq!(receipt["exit_code"], 7);
        assert!(String::from_utf8_lossy(&output.stderr).contains("warning"));
        assert!(!fixture.path(FAILURE_LOG).exists());
    }

    #[test]
    fn failure_log_cannot_recreate_a_deleted_tracked_file_even_under_an_ignored_directory() {
        let fixture = Fixture::new("fail", 10);
        fixture.prepare();
        let path = fixture.path(FAILURE_LOG);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "tracked").unwrap();
        let add = Fixture::git_command(fixture.root())
            .args(["add", "-f", "--", FAILURE_LOG])
            .output()
            .unwrap();
        assert!(add.status.success(), "{add:?}");
        fs::remove_file(&path).unwrap();
        let (output, receipt) = fixture.verify_with(&["--failure-log"]);
        assert_eq!(receipt["status"], "failed");
        assert!(String::from_utf8_lossy(&output.stderr).contains("Git must ignore"));
        assert!(!path.exists());
    }

    #[test]
    fn literal_argv_and_cwd_are_observed_without_shell_expansion() {
        let literal = "$(touch SHOULD_NOT_EXIST); echo injected";
        let argv = vec![
            "../.mastermind/probe.sh".into(),
            "args".into(),
            "two words".into(),
            literal.into(),
            "".into(),
        ];
        let fixture = Fixture::with_argv(argv, "sub", 10);
        fixture.prepare();
        let (output, receipt) = fixture.verify();
        assert!(output.status.success(), "{output:?}");
        let expected = format!("two words\n{literal}\n\n");
        assert_eq!(
            receipt["stdout"]["sha256"],
            Sha256::digest(expected.as_bytes())
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>()
        );
        assert!(!fixture.path("sub/SHOULD_NOT_EXIST").exists());
    }

    #[test]
    fn stale_dependency_spec_preflight_and_executable_invalidate_receipts() {
        for change in [
            "dependency",
            "hidden_dependency",
            "spec",
            "preflight",
            "executable",
            "head",
        ] {
            let fixture = Fixture::new("success", 10);
            fixture.prepare();
            assert!(fixture.verify().0.status.success());
            fixture.write_report();
            match change {
                "dependency" => {
                    fs::write(fixture.path("sub/README.md"), "changed dependency\n").unwrap()
                }
                "hidden_dependency" => {
                    assert!(Fixture::git_command(fixture.root())
                        .args(["update-index", "--assume-unchanged", "sub/README.md"])
                        .status()
                        .unwrap()
                        .success());
                    fs::write(fixture.path("sub/README.md"), "hidden dependency change\n").unwrap();
                }
                "spec" => {
                    let spec = fs::read_to_string(fixture.path(SPEC)).unwrap();
                    fs::write(
                        fixture.path(SPEC),
                        spec.replace("Update the service.", "Update the service safely."),
                    )
                    .unwrap();
                    let pre = fixture.run(&["run-task", SPEC, "--pre-only"]);
                    assert!(pre.status.success(), "{pre:?}");
                }
                "preflight" => assert!(fixture
                    .run(&["run-task", SPEC, "--pre-only"])
                    .status
                    .success()),
                "executable" => fs::write(
                    fixture.path(".mastermind/probe.sh"),
                    format!("{PROBE}\n# changed executable\n"),
                )
                .unwrap(),
                "head" => assert!(Fixture::git_command(fixture.root())
                    .args(["commit", "--allow-empty", "-q", "-m", "new head"])
                    .status()
                    .unwrap()
                    .success()),
                _ => unreachable!(),
            }
            assert_receipt_broken(&fixture);
        }
    }

    #[test]
    fn ignored_verification_inputs_are_bound_without_binding_mutable_controller_artifacts() {
        for script in [
            ".mastermind/tasks/001-receipts/verify/check.sh",
            ".mastermind/custom/check.sh",
        ] {
            let fixture = Fixture::with_argv(vec!["/bin/sh".into(), script.into()], ".", 10);
            fs::create_dir_all(fixture.path(script).parent().unwrap()).unwrap();
            fs::write(fixture.path(script), "exit 0\n").unwrap();
            if script.contains("/custom/") {
                let body = fs::read_to_string(fixture.path(SPEC)).unwrap();
                fs::write(
                    fixture.path(SPEC),
                    body.replace(
                        "timeout_secs: 10",
                        &format!("timeout_secs: 10\n    inputs: [{script}]"),
                    ),
                )
                .unwrap();
            }
            fixture.prepare();
            assert!(fixture.verify().0.status.success());
            fixture.write_report();
            fs::write(fixture.path(".mastermind/controller-note"), "mutable note").unwrap();
            assert_eq!(fixture.audit().1["verdict"], "held");

            fs::write(fixture.path(script), "exit 19\n").unwrap();
            let (_, audit) = fixture.audit();
            assert_eq!(audit["verdict"], "broken", "{script}: {audit}");
            assert!(
                audit.to_string().contains("receipt_snapshot_changed"),
                "{audit}"
            );
            let (output, receipt) = fixture.verify();
            assert!(!output.status.success());
            assert_eq!(receipt["exit_code"], 19);
        }
    }

    #[test]
    fn large_tracked_worktree_bytes_are_observed_and_mutations_change_the_snapshot() {
        let fixture = Fixture::new("success", 30);
        let path = fixture.path("large.bin");
        let file = fs::File::create(&path).unwrap();
        file.set_len(8 * 1024 * 1024).unwrap();
        assert!(Fixture::git_command(fixture.root())
            .args(["add", "large.bin"])
            .status()
            .unwrap()
            .success());
        assert!(Fixture::git_command(fixture.root())
            .args(["commit", "-qm", "large baseline"])
            .status()
            .unwrap()
            .success());
        assert!(Fixture::git_command(fixture.root())
            .args(["tag", "-f", "baseline"])
            .status()
            .unwrap()
            .success());
        fixture.prepare();
        let (output, receipt) = fixture.verify();
        assert!(output.status.success(), "{output:?}");
        assert_eq!(receipt["status"], "passed");
        fixture.write_report();
        assert_eq!(fixture.audit().1["verdict"], "held");
        use std::io::{Seek, SeekFrom, Write};
        let mut file = fs::OpenOptions::new().write(true).open(&path).unwrap();
        file.seek(SeekFrom::End(-1)).unwrap();
        file.write_all(b"x").unwrap();
        let (output, changed) = fixture.verify();
        assert!(output.status.success(), "{output:?}");
        assert_eq!(changed["status"], "passed");
        assert_eq!(changed["snapshot_before"], changed["snapshot_after"]);
        assert_ne!(changed["snapshot_before"], receipt["snapshot_before"]);
        let audit = fixture.run(&[
            "audit-spec",
            SPEC,
            "--since",
            "baseline",
            "--executor-report",
            REPORT,
            "--json",
        ]);
        // The indexer skips a file over 5 MiB, so the audit reads the change
        // as one the report left out, not as a stale index.
        assert!(!audit.status.success());
        let verdict: serde_json::Value = serde_json::from_slice(&audit.stdout).unwrap();
        assert_eq!(verdict["verdict"], "broken", "{audit:?}");
        assert!(
            verdict["findings"]
                .as_array()
                .unwrap()
                .iter()
                .any(|finding| finding["kind"] == "unexpected_file"
                    && finding["file"] == "large.bin"),
            "{audit:?}"
        );
    }

    #[test]
    fn unsupported_observed_inputs_are_rejected_before_handoff() {
        for case in ["unsafe-link", "submodule", "large-file"] {
            let fixture = Fixture::new("success", 10);
            let reason = match case {
                "unsafe-link" => {
                    symlink("../outside.txt", fixture.path("input-link")).unwrap();
                    assert!(Fixture::git_command(fixture.root())
                        .args(["add", "input-link"])
                        .status()
                        .unwrap()
                        .success());
                    "verification_snapshot_symlink_target_unsafe"
                }
                "submodule" => {
                    let oid = Fixture::git_command(fixture.root())
                        .args(["rev-parse", "HEAD"])
                        .output()
                        .unwrap();
                    let entry = format!(
                        "160000,{},vendor/module",
                        String::from_utf8(oid.stdout).unwrap().trim()
                    );
                    assert!(Fixture::git_command(fixture.root())
                        .args(["update-index", "--add", "--cacheinfo", &entry])
                        .status()
                        .unwrap()
                        .success());
                    "verification_snapshot_unsupported_git_entry"
                }
                "large-file" => {
                    fs::File::create(fixture.path("large.bin"))
                        .unwrap()
                        .set_len(512 * 1024 * 1024 + 1)
                        .unwrap();
                    assert!(Fixture::git_command(fixture.root())
                        .args(["add", "large.bin"])
                        .status()
                        .unwrap()
                        .success());
                    "verification_snapshot_total_byte_limit: `large.bin` has 536870913 bytes"
                }
                _ => unreachable!(),
            };
            assert!(Fixture::git_command(fixture.root())
                .args(["commit", "-qm", "input fixture"])
                .status()
                .unwrap()
                .success());
            let preflight = fixture.run(&["run-task", SPEC, "--pre-only"]);
            assert!(!preflight.status.success(), "{case}: {preflight:?}");
            assert!(
                String::from_utf8_lossy(&preflight.stderr).contains(reason),
                "{case}: {preflight:?}"
            );
            assert!(
                !fixture.path(STATE).exists(),
                "{case}: must not approve unsupported inputs"
            );
            assert!(
                !fixture.path(".mastermind/ran").exists(),
                "{case}: must not execute a check"
            );
        }
    }

    #[test]
    fn input_mutation_during_execution_is_not_a_pass() {
        let fixture = Fixture::new("change", 10);
        fixture.prepare();
        let (output, receipt) = fixture.verify();
        assert!(!output.status.success());
        assert_eq!(receipt["exit_code"], 0);
        assert_eq!(receipt["status"], "input_changed");
        fixture.write_report();
        assert_receipt_broken(&fixture);
    }

    #[test]
    fn timeout_output_limit_and_successful_parent_cleanup_are_real_process_boundaries() {
        let fixture = Fixture::new("sleep", 1);
        fixture.prepare();
        let start = Instant::now();
        let (output, receipt) = fixture.verify();
        assert!(!output.status.success());
        assert_eq!(receipt["status"], "timeout");
        assert!(start.elapsed() < Duration::from_secs(10));
        let child: i32 = fs::read_to_string(fixture.path(".mastermind/child"))
            .unwrap()
            .parse()
            .unwrap();
        no_running_process(child);

        let fixture = Fixture::new("output", 10);
        fixture.prepare();
        let (output, receipt) = fixture.verify();
        assert!(!output.status.success());
        assert_eq!(receipt["status"], "output_limit");

        let fixture = Fixture::new("background", 10);
        fixture.prepare();
        let (output, receipt) = fixture.verify();
        assert!(output.status.success(), "{output:?}: {receipt}");
        let child: i32 = fs::read_to_string(fixture.path(".mastermind/child"))
            .unwrap()
            .parse()
            .unwrap();
        no_running_process(child);
    }

    #[test]
    fn concurrent_writer_and_interruption_leave_no_success_receipt() {
        let fixture = Fixture::new("sleep", 30);
        fixture.prepare();
        let mut runner = fixture.spawn_verification();
        fixture.await_started();
        let second = fixture.run(&["verification", "run", SPEC, "--id", "unit", "--json"]);
        assert!(!second.status.success());
        assert!(
            String::from_utf8_lossy(&second.stderr).contains("verification_busy"),
            "{second:?}"
        );
        // SAFETY: this is the owned CLI child created by the fixture.
        unsafe {
            libc::kill(runner.id() as i32, libc::SIGTERM);
        }
        assert!(!runner.wait().unwrap().success());
        let receipt: Value =
            serde_json::from_slice(&fs::read(fixture.path(RECEIPT)).unwrap()).unwrap();
        assert_eq!(receipt["status"], "interrupted");
        let child: i32 = fs::read_to_string(fixture.path(".mastermind/child"))
            .unwrap()
            .parse()
            .unwrap();
        no_running_process(child);
    }

    #[test]
    fn a_closed_terminal_interrupts_the_check_instead_of_orphaning_it() {
        let fixture = Fixture::new("sleep", 30);
        fixture.prepare();
        let mut runner = fixture.spawn_verification();
        fixture.await_started();
        // SAFETY: this is the owned CLI child created by the fixture.
        unsafe {
            libc::kill(runner.id() as i32, libc::SIGHUP);
        }
        assert!(!runner.wait().unwrap().success());
        let receipt: Value =
            serde_json::from_slice(&fs::read(fixture.path(RECEIPT)).unwrap()).unwrap();
        assert_eq!(receipt["status"], "interrupted");
        let child: i32 = fs::read_to_string(fixture.path(".mastermind/child"))
            .unwrap()
            .parse()
            .unwrap();
        no_running_process(child);
    }

    #[test]
    fn killed_runner_leaves_pending_and_cannot_reuse_old_success() {
        let fixture = Fixture::new("switch", 30);
        fixture.prepare();
        assert!(fixture.verify().0.status.success());
        fs::write(fixture.path(".mastermind/block"), "block").unwrap();
        let mut runner = fixture.spawn_verification();
        fixture.await_started();
        let group: i32 = fs::read_to_string(fixture.path(".mastermind/started"))
            .unwrap()
            .parse()
            .unwrap();
        runner.kill().unwrap();
        runner.wait().unwrap();
        // SIGKILL cannot run Rust cleanup; the test owns and removes its child group.
        unsafe {
            libc::kill(-group, libc::SIGKILL);
        }
        let receipt: Value =
            serde_json::from_slice(&fs::read(fixture.path(RECEIPT)).unwrap()).unwrap();
        assert_eq!(receipt["status"], "pending");
        assert_eq!(receipt["attempt"], 2);
        fixture.write_report();
        assert_receipt_broken(&fixture);
    }

    #[test]
    fn malformed_large_and_linked_receipts_fail_closed() {
        let fixture = Fixture::new("success", 10);
        fixture.prepare();
        assert!(fixture.verify().0.status.success());
        fixture.write_report();
        let original = fs::read(fixture.path(RECEIPT)).unwrap();
        fs::write(fixture.path(RECEIPT), b"{invalid").unwrap();
        assert_receipt_broken(&fixture);
        fs::write(fixture.path(RECEIPT), vec![b' '; 128 * 1024 + 1]).unwrap();
        assert_receipt_broken(&fixture);
        fs::remove_file(fixture.path(RECEIPT)).unwrap();
        let outside = tempfile::NamedTempFile::new().unwrap();
        fs::write(outside.path(), &original).unwrap();
        symlink(outside.path(), fixture.path(RECEIPT)).unwrap();
        assert_receipt_broken(&fixture);
        let runner = fixture.run(&["verification", "run", SPEC, "--id", "unit"]);
        assert!(!runner.status.success());
        assert_eq!(fs::read(outside.path()).unwrap(), original);
    }

    #[test]
    fn a_receipt_from_another_repository_cannot_satisfy_the_same_task_name() {
        let source = Fixture::new("success", 10);
        source.prepare();
        assert!(source.verify().0.status.success());
        let destination = Fixture::new("success", 10);
        destination.prepare();
        destination.write_report();
        fs::create_dir_all(destination.path(RECEIPT).parent().unwrap()).unwrap();
        fs::write(destination.path(RECEIPT).with_file_name("run.lock"), "").unwrap();
        fs::copy(source.path(RECEIPT), destination.path(RECEIPT)).unwrap();
        assert_receipt_broken(&destination);
    }

    #[test]
    fn malformed_run_declarations_cannot_enter_approved_state() {
        let fixture = Fixture::new("success", 10);
        let source = fs::read_to_string(fixture.path(SPEC)).unwrap();
        let metadata: Value = serde_norway::from_str(source.split("---").nth(1).unwrap()).unwrap();
        let body = source.splitn(3, "---").nth(2).unwrap();
        for invalid in [
            "command",
            "cwd",
            "duplicate",
            "unknown",
            "timeout",
            "empty_argv",
            "input_escape",
            "duplicate_input",
        ] {
            let mut value = metadata.clone();
            match invalid {
                "command" => value["verify"][0]["cmd"] = json!("true"),
                "cwd" => value["verify"][0]["run"]["cwd"] = json!("../outside"),
                "duplicate" => {
                    let entry = value["verify"][0].clone();
                    value["verify"].as_array_mut().unwrap().push(entry);
                }
                "unknown" => value["verify"][0]["run"]["ignored"] = json!(true),
                "timeout" => value["verify"][0]["run"]["timeout_secs"] = json!(0),
                "empty_argv" => value["verify"][0]["run"]["argv"] = json!([]),
                "input_escape" => value["verify"][0]["run"]["inputs"] = json!(["../outside"]),
                "duplicate_input" => {
                    value["verify"][0]["run"]["inputs"] = json!(["check.sh", "check.sh"])
                }
                _ => unreachable!(),
            }
            fs::write(
                fixture.path(SPEC),
                format!("---\n{}---{body}", serde_norway::to_string(&value).unwrap()),
            )
            .unwrap();
            let output = fixture.run(&["run-task", SPEC, "--pre-only"]);
            assert!(!output.status.success(), "{invalid}: {output:?}");
            assert!(!fixture.path(STATE).exists(), "{invalid}");
            assert!(!fixture.path(".mastermind/ran").exists(), "{invalid}");
        }
    }

    #[test]
    fn legacy_report_only_contract_stays_compatible_and_invalid_run_is_not_downgraded() {
        let fixture = Fixture::new("success", 10);
        let original = fs::read_to_string(fixture.path(SPEC)).unwrap();
        let mut metadata: Value =
            serde_norway::from_str(original.split("---").nth(1).unwrap()).unwrap();
        metadata["verify"][0].as_object_mut().unwrap().remove("run");
        let body = original.splitn(3, "---").nth(2).unwrap();
        fs::write(
            fixture.path(SPEC),
            format!(
                "---\n{}---{body}",
                serde_norway::to_string(&metadata).unwrap()
            ),
        )
        .unwrap();
        fixture.prepare();
        fixture.write_report();
        let output = fixture.post();
        assert!(output.status.success(), "{output:?}");
        assert!(!fixture.path(".mastermind/ran").exists());

        let fixture = Fixture::new("success", 10);
        let source = fs::read_to_string(fixture.path(SPEC)).unwrap();
        fs::write(
            fixture.path(SPEC),
            source.replace("timeout_secs: 10", "timeout_secs: 0"),
        )
        .unwrap();
        let output = fixture.run(&["run-task", SPEC, "--pre-only"]);
        assert!(!output.status.success(), "{output:?}");
        assert!(!fixture.path(STATE).exists());
    }
}

#[cfg(not(unix))]
#[test]
fn unsupported_platform_refuses_before_loading_or_executing_a_command() {
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_mmcg"))
        .args([
            "verification",
            "run",
            "missing-spec.md",
            "--id",
            "unit",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr)
        .contains("verification_execution_unsupported_platform"));
}
