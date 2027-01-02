//! Semantic review through the public CLI, using deliberately judged fixtures.
//! Passing checks never fill in a semantic verdict on behalf of the reviewer.

#![cfg(unix)]

#[path = "support/cli_path.rs"]
mod cli_path;
#[path = "../src/test_executable.rs"]
mod test_executable;

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output};

const TASK: &str = ".mastermind/tasks/001-review";
const SPEC: &str = ".mastermind/tasks/001-review/spec.md";
const STATE: &str = ".mastermind/tasks/001-review/state.json";
const REPORT: &str = ".mastermind/tasks/001-review/executor-report.md";
const REVIEW: &str = ".mastermind/tasks/001-review/semantic-review.json";
const INPUT: &str = ".mastermind/tasks/001-review/review-input.json";
const HISTORY: &str = ".mastermind/tasks/001-review/history-review.md";
const CONTEXT: &str = "CONTEXT.md";
const LESSONS: &str = ".mastermind/tasks/_lessons.md";
const EXECUTABLE: &str = ".mastermind/check.sh";
const PROBE: &str = r##"#!/bin/sh
set -eu
printf '%s\n' "$1" >> .mastermind/check-runs
case "$1" in
  unit) /usr/bin/grep -q 'return 2' service.py || exit 9 ;;
  integration) /usr/bin/grep -q '^def keep():' service.py || exit 8 ;;
  *) exit 7 ;;
esac
printf 'PRIVATE_REVIEW_CHECK_OUTPUT\n'
"##;

struct Fixture {
    _temp: tempfile::TempDir,
    cli_path: std::ffi::OsString,
    root: PathBuf,
    home: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        Self::new_with_history_sources(false)
    }

    fn new_with_history_sources(present: bool) -> Self {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("project");
        let home = temp.path().join("home");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&home).unwrap();
        let fixture = Self {
            cli_path: cli_path::isolated(temp.path(), None),
            root: root.canonicalize().unwrap(),
            home: home.canonicalize().unwrap(),
            _temp: temp,
        };
        fixture.write(".gitignore", ".mastermind/\n");
        fixture.write("service.py", "def keep():\n    return 1\n");
        fixture.write("dependency.txt", "stable dependency\n");
        if present {
            fixture.write(
                CONTEXT,
                "# Project context\nThe service has one existing function.\n",
            );
            fixture.write(
                LESSONS,
                "# Project lessons\nUse a failing check before changing behavior.\n",
            );
        }
        for args in [
            vec!["init", "-q", "--initial-branch=main"],
            vec!["config", "user.name", "Review Fixture"],
            vec!["config", "user.email", "review@example.invalid"],
            vec!["config", "commit.gpgsign", "false"],
            vec!["config", "core.hooksPath", ""],
            vec!["add", "."],
            vec!["commit", "-qm", "Synthetic review baseline"],
        ] {
            fixture.git(&args);
        }
        test_executable::write_executable(fixture.path(EXECUTABLE), PROBE);
        let checks: Vec<Value> = ["unit", "integration"].into_iter().map(|id| json!({
            "cmd":format!("./{EXECUTABLE} {id}"),
            "run":{"id":id, "argv":[format!("./{EXECUTABLE}"),id], "cwd":".", "timeout_secs":10}
        })).collect();
        let metadata = json!({"mode":"verified", "touches":[{"file":"service.py", "symbols":["keep"]}],
            "verify":checks, "acceptance":[{"id":"service-result", "statement":"The existing keep function returns two.", "checks":["unit","integration"]}]});
        fixture.write(SPEC, &format!("---\n{}---\n# Semantic review fixture\n\n## Goals\nReturn two from the service.\n\n## Scope\nEdit the existing service.\n\n## Acceptance Criteria\nThe existing keep function returns two.\n\n## Tests Plan\nRun both declared checks.\n\n## Final Verification\nRun the checks after the edit.\n", serde_norway::to_string(&metadata).unwrap()));
        fixture.index();
        fixture
    }

    fn held() -> Self {
        Self::new().hold()
    }

    fn hold(self) -> Self {
        let fixture = self;
        assert_success(&fixture.run(&["run-task", SPEC, "--pre-only"]));
        fixture.write("service.py", "def keep():\n    return 2\n");
        fixture.index();
        for id in ["unit", "integration"] {
            assert_success(&fixture.run(&["verification", "run", SPEC, "--id", id, "--json"]));
        }
        let verifications: Vec<Value> = ["unit", "integration"].into_iter().map(|id| json!({
            "cmd":format!("./{EXECUTABLE} {id}"), "result":"pass", "observed":{"exit_code":0}
        })).collect();
        fixture.write(REPORT, &json!({"schema_version":1, "spec":SPEC, "status":"complete", "phases":[],
            "files_modified":["service.py"], "claims":[], "defects":[], "verifications":verifications}).to_string());
        assert_success(&fixture.run(&["run-task", SPEC, "--post-only"]));
        assert_eq!(fixture.state()["status"], "history_review_required");
        fixture
    }

    fn path(&self, path: &str) -> PathBuf {
        self.root.join(path)
    }
    fn write(&self, path: &str, body: &str) {
        let path = self.path(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, body).unwrap();
    }
    fn command(&self, program: impl AsRef<std::ffi::OsStr>) -> Command {
        let mut command = Command::new(program);
        command
            .current_dir(&self.root)
            .env_clear()
            .env("PATH", &self.cli_path)
            .env("HOME", &self.home)
            .env("USERPROFILE", &self.home)
            .env("CODEX_HOME", self.home.join("codex"))
            .env("XDG_CONFIG_HOME", self.home.join("config"))
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("MMCG_GIT_TIMEOUT_MS", "20000");
        command
    }
    fn git(&self, args: &[&str]) -> Output {
        let output = self.command("/usr/bin/git").args(args).output().unwrap();
        assert_success(&output);
        output
    }
    fn run(&self, args: &[&str]) -> Output {
        self.command(env!("CARGO_BIN_EXE_mmcg"))
            .args(["--index", ".mastermind/index.db"])
            .args(args)
            .output()
            .unwrap()
    }
    fn index(&self) {
        assert_success(&self.run(&["index", "."]));
    }
    fn state(&self) -> Value {
        serde_json::from_slice(&fs::read(self.path(STATE)).unwrap()).unwrap()
    }
    fn request(&self) -> Value {
        let output = self.run(&["review-task", "prepare", SPEC, "--json"]);
        assert_success(&output);
        parse(&output)
    }
    fn follow_up(&self) -> Value {
        let output = self.run(&["review-task", "follow-up", SPEC, "--json"]);
        assert_success(&output);
        parse(&output)
    }
    fn edit_frontmatter(&self, edit: impl FnOnce(&mut Value)) {
        let body = fs::read_to_string(self.path(SPEC)).unwrap();
        let (frontmatter, content) = body
            .strip_prefix("---\n")
            .unwrap()
            .split_once("---\n")
            .unwrap();
        let mut metadata: Value = serde_norway::from_str(frontmatter).unwrap();
        edit(&mut metadata);
        self.write(
            SPEC,
            &format!(
                "---\n{}---\n{content}",
                serde_norway::to_string(&metadata).unwrap()
            ),
        );
    }
    fn status(&self) -> (Output, Value) {
        let output = self.run(&["review-task", "status", SPEC, "--json"]);
        let value = parse(&output);
        (output, value)
    }
    fn submit(&self, report: &Value) -> (Output, Value) {
        self.write(INPUT, &report.to_string());
        let output = self.run(&["review-task", "submit", SPEC, "--report", INPUT, "--json"]);
        let value = parse(&output);
        (output, value)
    }
    fn rejected_submit(&self, body: &str) -> String {
        self.write(INPUT, body);
        let output = self.run(&["review-task", "submit", SPEC, "--report", INPUT, "--json"]);
        assert!(!output.status.success(), "{output:?}");
        assert!(output.stdout.is_empty(), "{output:?}");
        String::from_utf8(output.stderr).unwrap()
    }
    fn submit_positive(&self) -> Value {
        let report = positive(&self.request());
        let (output, accepted) = self.submit(&report);
        assert_success(&output);
        assert_eq!(accepted["status"], "accepted");
        accepted
    }
    fn finish_markdown(&self) {
        // Deliberately author the old Markdown contract. For a new structured
        // review this must never substitute for typed history decisions.
        self.write(HISTORY, &format!(
            "# Legacy history review\n\n- **Audit snapshot:** {}\n- **Context:** not applicable\n- **Lesson:** not applicable\n- **Reason:** the local return-value change introduces no durable project knowledge\n",
            self.state()["history_snapshot_sha256"].as_str().unwrap()
        ));
    }
    fn require_blocked_completion(&self) {
        let output = self.run(&["run-task", SPEC]);
        assert!(
            !String::from_utf8_lossy(&output.stdout).contains("Task complete —"),
            "{output:?}"
        );
        assert_ne!(self.state()["status"], "learned");
    }
}

fn assert_success(output: &Output) {
    assert!(
        output.status.success(),
        "stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}
fn parse(output: &Output) -> Value {
    serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|error| panic!("invalid JSON: {error}: {output:?}"))
}
fn error_line(rule: &str) -> String {
    format!("mmcg error: {rule}\n")
}
fn sha(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn positive(request: &Value) -> Value {
    let mut report = request["draft"].clone();
    report["reviewer"] = json!({"kind":"human", "name":"Synthetic service reviewer"});
    // This deliberately authored judgment applies only to the tiny fixture.
    for item in report["criteria"].as_array_mut().unwrap() {
        item["status"] = json!("satisfied");
        item["reason"] = json!("The existing zero-argument function has one return expression, now the literal two, and both declared checks support that change.");
        item["evidence"] = json!(["check:unit", "check:integration", "spec"]);
    }
    report["verification_quality"] = json!({"status":"satisfied", "reason":"The unit check rejects the original return value and the integration check verifies that the existing function remains available.", "evidence":["check:unit","check:integration"]});
    report["scope_control"] = json!({"status":"satisfied", "reason":"The worktree changes only the declared service function; no other tracked product file is modified.", "evidence":["worktree","spec"]});
    report["proportionality"] = json!({"status":"satisfied", "reason":"Changing one return literal is sufficient for this requirement and introduces no new abstraction or dependency.", "evidence":["worktree","executor-report"]});
    report["history"] = json!({
        "context":{"decision":"no_change", "reason":"The one-line service fix does not change any durable project interface or architecture; no further context update is needed for the current canonical file.", "evidence":["knowledge:context","spec"]},
        "lessons":{"decision":"no_change", "reason":"The fixture is a routine literal correction and adds no reusable engineering lesson beyond the current canonical file.", "evidence":["knowledge:lessons","check:unit"]}
    });
    report
}

#[test]
fn symbol_free_moves_reapprove_and_reach_held_review_with_the_original_baseline() {
    for staged in [false, true] {
        let fixture = Fixture::new();
        let test_source = "describe('x', () => { it('y', () => {}); });\n";
        let barrel_source = "export * from './keep';\n";
        fixture.write("src/keep.ts", "export function keep() { return 1; }\n");
        fixture.write("src/old.test.ts", test_source);
        fixture.write("src/index.ts", barrel_source);
        fixture.git(&["add", "src"]);
        fixture.git(&["commit", "-qm", "Files without indexed declarations"]);
        fixture.index();
        let store = mmcg::store::Store::open(fixture.path(".mastermind/index.db")).unwrap();
        for path in ["src/old.test.ts", "src/index.ts"] {
            assert!(store
                .symbols_in_file(path)
                .unwrap()
                .iter()
                .all(|symbol| symbol.kind == "module"));
        }
        drop(store);
        fixture.write(".mastermind/expected-test.ts", test_source);
        fixture.write(".mastermind/expected-barrel.ts", barrel_source);
        fixture.write(EXECUTABLE, "#!/bin/sh\nset -eu\ntest ! -e src/old.test.ts\ntest ! -e src/index.ts\n/usr/bin/cmp .mastermind/expected-test.ts src/new.test.ts\n/usr/bin/cmp .mastermind/expected-barrel.ts src/barrel.ts\n");
        fixture.write(SPEC, "---\nmode: verified\n---\n# Move files without declarations\n\n## Goals\nMove the test and re-export barrel without changing their contents.\n\n## Scope\nReplace the two old paths with their new destinations.\n\n## Acceptance Criteria\nBoth new files have the original contents and both old paths are absent.\n\n## Tests Plan\nCompare the destination bytes and check source absence.\n\n## Final Verification\nRun the declared move check.\n");
        fixture.edit_frontmatter(|metadata| {
            metadata["touches"] = json!([
                {"file":"src/old.test.ts", "scope":"file", "reason":"Move the callback-only test"},
                {"file":"src/index.ts", "scope":"file", "reason":"Move the re-export barrel"}
            ]);
            metadata["creates"] = json!(["src/new.test.ts", "src/barrel.ts"]);
            metadata["verify"] = json!([{"cmd":format!("./{EXECUTABLE} move"),
                "run":{"id":"move", "argv":[format!("./{EXECUTABLE}"),"move"], "cwd":".", "timeout_secs":10}}]);
            metadata["acceptance"] = json!([{"id":"moved", "statement":"Both files retain their contents at the new paths and the old paths are absent.", "checks":["move"]}]);
        });
        assert_success(&fixture.run(&["run-task", SPEC, "--pre-only"]));
        let initial = fixture.state();
        assert!(initial["initial_worktree"].is_object());
        assert!(initial["baseline_ref"].is_string());
        fs::rename(
            fixture.path("src/old.test.ts"),
            fixture.path("src/new.test.ts"),
        )
        .unwrap();
        fs::rename(fixture.path("src/index.ts"), fixture.path("src/barrel.ts")).unwrap();
        if staged {
            fixture.git(&["add", "-A", "src"]);
            let status = fixture.git(&["diff", "--cached", "--name-status", "-M"]);
            assert!(String::from_utf8_lossy(&status.stdout).contains("R100"));
        }
        fixture.edit_frontmatter(|metadata| {
            for touch in metadata["touches"].as_array_mut().unwrap() {
                touch["scope"] = json!("delete");
            }
        });
        // Exercise amendment recovery and then an unchanged-contract retry.
        for _ in 0..2 {
            assert_success(&fixture.run(&["run-task", SPEC, "--pre-only"]));
            let state = fixture.state();
            assert_eq!(state["baseline_ref"], initial["baseline_ref"]);
            assert_eq!(state["initial_worktree"], initial["initial_worktree"]);
        }
        let standalone = fixture.run(&["verify-spec", SPEC, "--json"]);
        assert!(!standalone.status.success());
        assert!(parse(&standalone)["errors"]
            .as_array()
            .unwrap()
            .iter()
            .any(|error| error["kind"] == "missing_file"));
        assert_success(&fixture.run(&["verification", "run", SPEC, "--id", "move", "--json"]));
        fixture.write(REPORT, &json!({"schema_version":1,"spec":SPEC,"status":"complete","phases":[],
            "files_modified":["src/old.test.ts","src/new.test.ts","src/index.ts","src/barrel.ts"],
            "claims":[],"defects":[],"verifications":[{"cmd":format!("./{EXECUTABLE} move"),"result":"pass","observed":{"exit_code":0}}]}).to_string());
        let post = fixture.run(&["run-task", SPEC, "--post-only"]);
        assert_success(&post);
        assert!(String::from_utf8_lossy(&post.stdout).contains("Held"));
        assert_eq!(fixture.state()["status"], "history_review_required");
        let request = fixture.request();
        assert_eq!(request["draft"]["criteria"][0]["id"], "moved");
        assert!(request["target"]["evidence"]["check:move"].is_object());
    }
}

#[test]
fn green_checks_and_history_markdown_do_not_supply_a_semantic_review() {
    let fixture = Fixture::held();
    fixture.finish_markdown();
    let post = fixture.run(&["run-task", SPEC, "--post-only"]);
    assert!(!String::from_utf8_lossy(&post.stdout).contains("Task complete —"));
    assert_ne!(fixture.state()["status"], "learned");
    fixture.finish_markdown();
    fixture.require_blocked_completion();
    let (output, status) = fixture.status();
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(status["status"], "missing", "{status}");
    assert!(!fixture.path(REVIEW).exists());
}

#[test]
fn prepare_is_read_only_and_unknown_until_typed_positive_review_closes_across_processes() {
    let fixture = Fixture::new();
    assert!(!fixture
        .run(&["review-task", "prepare", SPEC, "--json"])
        .status
        .success());
    assert!(!fixture.path(REVIEW).exists());

    let fixture = Fixture::held();
    let before_state = fs::read(fixture.path(STATE)).unwrap();
    let before_checks = fs::read(fixture.path(".mastermind/check-runs")).unwrap();
    let request = fixture.request();
    assert!(request["instructions"].as_str().unwrap().contains(
        "Allowed values: every status is satisfied, unsatisfied or unknown; reviewer.kind is human or llm; both history decisions are no_change, update_required or unknown. The draft leaves reviewer.kind and reviewer.name for you to declare."
    ));
    assert_eq!(request["target_revision"].as_str().unwrap().len(), 64);
    assert!(request["expected_review_revision"].is_null());
    assert_eq!(
        request["draft"]["target_revision"],
        request["target_revision"]
    );
    assert_eq!(
        request["draft"]["expected_review_revision"],
        request["expected_review_revision"]
    );
    assert_eq!(request["draft"]["criteria"].as_array().unwrap().len(), 1);
    assert_eq!(request["draft"]["criteria"][0]["id"], "service-result");
    for pointer in [
        "/draft/criteria/0/status",
        "/draft/verification_quality/status",
        "/draft/scope_control/status",
        "/draft/proportionality/status",
    ] {
        assert_eq!(request.pointer(pointer).unwrap(), "unknown", "{pointer}");
    }
    for kind in ["context", "lessons"] {
        assert_eq!(request["draft"]["history"][kind]["decision"], "unknown");
        assert_eq!(request["draft"]["history"][kind]["reason"], "");
        assert_eq!(request["draft"]["history"][kind]["evidence"], json!([]));
    }
    assert_eq!(
        request["target"]["project_history"],
        json!({
            "schema_version":1,
            "sources":{
                "context":{"path":CONTEXT,"sha256":null},
                "lessons":{"path":LESSONS,"sha256":null}
            }
        })
    );
    let evidence = request["target"]["evidence"].as_object().unwrap();
    for reference in [
        "spec",
        "executor-report",
        "audit",
        "release",
        "worktree",
        "check:unit",
        "check:integration",
        "knowledge:context",
        "knowledge:lessons",
    ] {
        assert!(evidence.contains_key(reference), "{reference}: {request}");
    }
    assert!(!request.to_string().contains("PRIVATE_REVIEW_CHECK_OUTPUT"));
    assert_eq!(fs::read(fixture.path(STATE)).unwrap(), before_state);
    assert_eq!(
        fs::read(fixture.path(".mastermind/check-runs")).unwrap(),
        before_checks
    );
    assert!(!fixture.path(REVIEW).exists());
    let (output, accepted) = fixture.submit(&positive(&request));
    assert_success(&output);
    assert_eq!(accepted["status"], "accepted");
    assert_eq!(accepted["history_status"], "resolved");
    assert_eq!(accepted["reviewer_identity_verified"], false);
    assert_eq!(
        accepted["semantic_accuracy"],
        "reviewer_assertion_not_independently_verified"
    );
    assert_eq!(accepted["overall_task_completion"], "not_evaluated");
    let revision = sha(&fs::read(fixture.path(REVIEW)).unwrap());
    assert_eq!(accepted["review_revision"], revision);
    assert_eq!(fixture.state()["semantic_review_sha256"], revision);
    assert_eq!(fixture.state()["semantic_review_required"], true);
    assert_eq!(fixture.state()["status"], "history_review_required");
    let (output, status) = fixture.status();
    assert_success(&output);
    assert_eq!(status["status"], "accepted");
    let informational_markdown = fs::read(fixture.path(HISTORY)).unwrap();
    assert!(!String::from_utf8_lossy(&informational_markdown).contains("**Context:** pending"));
    assert_success(&fixture.run(&["run-task", SPEC]));
    assert_eq!(fixture.state()["status"], "learned");
    let (output, status) = fixture.status();
    assert_success(&output);
    assert_eq!(status["status"], "accepted");
}

#[test]
fn repeated_postflight_preserves_current_review_and_keeps_ignored_lesson_changes_reviewable() {
    for lessons_changed in [false, true] {
        let fixture = Fixture::new_with_history_sources(true).hold();
        let accepted = fixture.submit_positive();
        let pinned = accepted["review_revision"].clone();
        let prior_review = fs::read(fixture.path(REVIEW)).unwrap();
        let prior_state = fixture.state();
        let observed_checks = fs::read(fixture.path(".mastermind/check-runs")).unwrap();
        let preserved_paths = [
            "service.py",
            "dependency.txt",
            CONTEXT,
            SPEC,
            REPORT,
            ".mastermind/tasks/001-review/verification/unit.json",
            ".mastermind/tasks/001-review/verification/integration.json",
        ];
        let preserved: Vec<_> = preserved_paths
            .iter()
            .map(|path| fs::read(fixture.path(path)).unwrap())
            .collect();
        let assert_preserved = || {
            assert_eq!(
                fs::read(fixture.path(".mastermind/check-runs")).unwrap(),
                observed_checks,
                "post-flight and review completion must not execute declared checks"
            );
            for (path, expected) in preserved_paths.iter().zip(&preserved) {
                assert_eq!(fs::read(fixture.path(path)).unwrap(), *expected, "{path}");
            }
        };

        if lessons_changed {
            fixture.git(&["check-ignore", "--quiet", LESSONS]);
            fixture.write(LESSONS, "# Project lessons\nFor this service fixture, observe the failing return-value check before replacing the literal and rerun it after the change.\n");
        }
        let post = fixture.run(&["run-task", SPEC, "--post-only"]);
        assert_success(&post);
        let state = fixture.state();
        assert_eq!(state["semantic_review_sha256"], pinned);
        assert_eq!(state["iteration"], prior_state["iteration"]);
        assert_eq!(state["risk"], "low");
        assert!(state["blocking_reason"].is_null());
        assert_eq!(fs::read(fixture.path(REVIEW)).unwrap(), prior_review);
        assert_preserved();

        if lessons_changed {
            assert_eq!(state["status"], "history_review_required");
            assert_eq!(state["next_step"], "review_history");
            let (output, stale) = fixture.status();
            assert!(!output.status.success());
            assert_eq!(stale["status"], "stale");
            // A held audit with an outdated canonical-knowledge assessment
            // remains directly reviewable; another mechanical audit is not needed.
            let fresh = fixture.request();
            assert_eq!(fresh["expected_review_revision"], pinned);
            assert_eq!(
                fresh["target"]["project_history"]["sources"]["lessons"]["sha256"],
                sha(&fs::read(fixture.path(LESSONS)).unwrap())
            );
            let (output, accepted) = fixture.submit(&positive(&fresh));
            assert_success(&output);
            assert_eq!(accepted["status"], "accepted");
            assert_eq!(accepted["history_status"], "resolved");
            assert_ne!(accepted["review_revision"], pinned);
            assert_success(&fixture.run(&["run-task", SPEC]));
            assert_eq!(fixture.state()["status"], "learned");
            assert_eq!(
                fixture.state()["semantic_review_sha256"],
                accepted["review_revision"]
            );
            assert_preserved();
        } else {
            assert_eq!(state["status"], "learned");
            assert_eq!(state["next_step"], "close");
            assert_success(&fixture.status().0);
        }
    }
}

#[test]
fn unknown_or_negative_judgments_are_stored_and_block_completion_despite_green_checks() {
    for unknown in [true, false] {
        let fixture = Fixture::held();
        let mut report = positive(&fixture.request());
        if unknown {
            report["criteria"][0]["status"] = json!("unknown");
            report["criteria"][0]["reason"] = json!("The reviewer has not evaluated whether these checks establish the required behavior.");
            report["criteria"][0]["evidence"] = json!([]);
        } else {
            report["verification_quality"]["status"] = json!("unsatisfied");
            report["verification_quality"]["reason"] = json!("Lexical matching alone is insufficient evidence for the behavior this reviewer requires.");
        }
        let (output, blocked) = fixture.submit(&report);
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        assert_eq!(blocked["status"], "blocked");
        assert!(fixture.path(REVIEW).exists());
        assert_eq!(
            fixture.state()["semantic_review_sha256"],
            blocked["review_revision"]
        );
        assert_eq!(fixture.status().1["status"], "blocked");
        fixture.finish_markdown();
        fixture.require_blocked_completion();
    }
}

#[test]
fn target_changes_revoke_review_including_git_assume_unchanged_content() {
    for change in [
        "code",
        "hidden_dependency",
        "spec",
        "receipt",
        "executable",
        "executor_report",
    ] {
        let fixture = Fixture::new();
        if change == "hidden_dependency" {
            fixture.git(&["update-index", "--assume-unchanged", "dependency.txt"]);
        }
        let fixture = fixture.hold();
        fixture.submit_positive();
        fixture.finish_markdown();
        let reviewed_record = fs::read(fixture.path(REVIEW)).unwrap();
        match change {
            "code" => fixture.write("service.py", "def keep():\n    return 3\n"),
            "hidden_dependency" => {
                let before = fixture
                    .command("/usr/bin/git")
                    .env("GIT_OPTIONAL_LOCKS", "0")
                    .args(["status", "--porcelain", "--", "dependency.txt"])
                    .output()
                    .unwrap();
                assert_success(&before);
                assert!(before.stdout.is_empty());
                let index = fs::read(fixture.path(".git/index")).unwrap();
                fixture.write("dependency.txt", "a hidden dependency change\n");
                let after = fixture
                    .command("/usr/bin/git")
                    .env("GIT_OPTIONAL_LOCKS", "0")
                    .args(["status", "--porcelain", "--", "dependency.txt"])
                    .output()
                    .unwrap();
                assert_success(&after);
                assert!(after.stdout.is_empty());
                assert_eq!(fs::read(fixture.path(".git/index")).unwrap(), index);
            }
            "spec" => {
                let body = fs::read_to_string(fixture.path(SPEC)).unwrap();
                fixture.write(SPEC, &(body + "\nA newly added requirement.\n"));
            }
            "receipt" => {
                let path = format!("{TASK}/verification/unit.json");
                let mut receipt: Value =
                    serde_json::from_slice(&fs::read(fixture.path(&path)).unwrap()).unwrap();
                receipt["run_id"] = json!("f".repeat(32));
                fixture.write(&path, &receipt.to_string());
            }
            "executable" => fixture.write(
                EXECUTABLE,
                &(PROBE.to_owned() + "\n# A different executable revision.\n"),
            ),
            "executor_report" => {
                let mut report: Value =
                    serde_json::from_slice(&fs::read(fixture.path(REPORT)).unwrap()).unwrap();
                report["verifications"][0]["output_excerpt"] =
                    json!("The report was changed after review.");
                fixture.write(REPORT, &report.to_string());
            }
            _ => unreachable!(),
        }
        let state = fs::read(fixture.path(STATE)).unwrap();
        let (output, status) = fixture.status();
        assert_eq!(output.status.code(), Some(1), "{change}: {output:?}");
        assert!(
            matches!(status["status"].as_str(), Some("stale" | "unavailable")),
            "{change}: {status}"
        );
        assert_eq!(
            fs::read(fixture.path(STATE)).unwrap(),
            state,
            "status must remain read-only"
        );
        fixture.require_blocked_completion();
        assert_eq!(
            fixture.state()["semantic_review_required"],
            true,
            "{change}"
        );
        assert_eq!(
            fs::read(fixture.path(REVIEW)).unwrap(),
            reviewed_record,
            "{change}"
        );
    }
}

#[test]
fn compare_and_swap_rejects_a_queued_positive_after_a_newer_negative() {
    let fixture = Fixture::held();
    let accepted = fixture.submit_positive();
    let request = fixture.request();
    assert_eq!(
        request["expected_review_revision"],
        accepted["review_revision"]
    );
    let queued_positive = positive(&request);
    let mut negative = queued_positive.clone();
    negative["criteria"][0]["status"] = json!("unsatisfied");
    negative["criteria"][0]["reason"] = json!("The reviewer rejects the declared check mapping as insufficient support for the requirement.");
    let (output, blocked) = fixture.submit(&negative);
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(blocked["status"], "blocked");
    assert_ne!(blocked["review_revision"], accepted["review_revision"]);
    let before = fs::read(fixture.path(REVIEW)).unwrap();
    fixture.write(INPUT, &queued_positive.to_string());
    let stale = fixture.run(&["review-task", "submit", SPEC, "--report", INPUT, "--json"]);
    assert!(!stale.status.success(), "{stale:?}");
    assert_eq!(fs::read(fixture.path(REVIEW)).unwrap(), before);
    assert_eq!(
        fixture.state()["semantic_review_sha256"],
        blocked["review_revision"]
    );
    assert_eq!(fixture.status().1["status"], "blocked");
    fixture.finish_markdown();
    fixture.require_blocked_completion();
}

#[test]
fn submit_rejects_a_prepared_assessment_after_its_evidence_changes() {
    let fixture = Fixture::held();
    let prepared = positive(&fixture.request());
    fixture.write("service.py", "def keep():\n    return 3\n");
    fixture.write(INPUT, &prepared.to_string());
    let output = fixture.run(&["review-task", "submit", SPEC, "--report", INPUT, "--json"]);
    assert!(!output.status.success(), "{output:?}");
    assert!(!fixture.path(REVIEW).exists());
    assert!(fixture.state()["semantic_review_sha256"].is_null());
    fixture.finish_markdown();
    fixture.require_blocked_completion();
}

#[test]
fn malformed_incomplete_or_unbound_assessments_cannot_overwrite_an_accepted_record() {
    let fixture = Fixture::held();
    fixture.submit_positive();
    let valid = positive(&fixture.request());
    let original = fs::read(fixture.path(REVIEW)).unwrap();
    for variant in [
        "malformed_json",
        "duplicate_key",
        "omitted_criterion",
        "duplicate_criterion",
        "unknown_reference",
        "missing_mapped_check",
        "placeholder_reason",
        "omitted_dimension",
        "empty_reviewer",
        "missing_history",
        "missing_history_context",
        "wrong_history_source",
        "placeholder_history_reason",
        "invalid_history_decision",
        "empty_history_evidence",
    ] {
        let mut invalid = valid.clone();
        match variant {
            "omitted_criterion" => invalid["criteria"] = json!([]),
            "duplicate_criterion" => {
                let duplicate = invalid["criteria"][0].clone();
                invalid["criteria"].as_array_mut().unwrap().push(duplicate);
            }
            "unknown_reference" => {
                invalid["criteria"][0]["evidence"] =
                    json!(["check:unit", "check:integration", "check:missing"])
            }
            "missing_mapped_check" => invalid["criteria"][0]["evidence"] = json!(["check:unit"]),
            "placeholder_reason" => invalid["criteria"][0]["reason"] = json!("pending"),
            "omitted_dimension" => {
                invalid.as_object_mut().unwrap().remove("proportionality");
            }
            "empty_reviewer" => invalid["reviewer"]["name"] = json!(""),
            "missing_history" => {
                invalid.as_object_mut().unwrap().remove("history");
            }
            "missing_history_context" => {
                invalid["history"]
                    .as_object_mut()
                    .unwrap()
                    .remove("context");
            }
            "wrong_history_source" => {
                invalid["history"]["context"]["evidence"] = json!(["knowledge:lessons"])
            }
            "placeholder_history_reason" => {
                invalid["history"]["context"]["reason"] = json!("pending")
            }
            "invalid_history_decision" => {
                invalid["history"]["context"]["decision"] = json!("updated")
            }
            "empty_history_evidence" => invalid["history"]["lessons"]["evidence"] = json!([]),
            "malformed_json" | "duplicate_key" => {}
            _ => unreachable!(),
        }
        let body = match variant {
            "malformed_json" => "{broken".into(),
            "duplicate_key" => invalid.to_string().replace(
                "\"schema_version\":1",
                "\"schema_version\":1,\"schema_version\":1",
            ),
            _ => invalid.to_string(),
        };
        fixture.write(INPUT, &body);
        let output = fixture.run(&["review-task", "submit", SPEC, "--report", INPUT, "--json"]);
        assert!(!output.status.success(), "{variant}: {output:?}");
        assert_eq!(
            fs::read(fixture.path(REVIEW)).unwrap(),
            original,
            "{variant}"
        );
    }
    let outside = fixture.home.join("outside-review.json");
    fs::write(&outside, valid.to_string()).unwrap();
    let output = fixture.run(&[
        "review-task",
        "submit",
        SPEC,
        "--report",
        outside.to_str().unwrap(),
        "--json",
    ]);
    assert!(!output.status.success());
    assert_eq!(fs::read(fixture.path(REVIEW)).unwrap(), original);
    assert_eq!(fixture.status().1["status"], "accepted");
}

#[test]
fn submit_names_the_first_broken_rule_and_where_it_is() {
    let fixture = Fixture::held();
    let request = fixture.request();
    let valid = positive(&request);

    type Edit = fn(&mut Value);
    let cases: [(&str, Edit, &str); 28] = [
        (
            "schema",
            |r| r["schema_version"] = json!(2),
            "semantic_review_schema_version_unsupported",
        ),
        (
            "revision",
            |r| r["target_revision"] = json!("stale"),
            "semantic_review_target_revision_mismatch",
        ),
        (
            "name",
            |r| r["reviewer"]["name"] = json!(""),
            "semantic_review_reviewer_name_invalid",
        ),
        (
            "kind",
            |r| r["reviewer"]["kind"] = Value::Null,
            "semantic_review_reviewer_kind_required",
        ),
        (
            "unknown criterion",
            |r| r["criteria"][0]["id"] = json!("other"),
            "criteria[0]: semantic_review_unknown_criterion",
        ),
        (
            "duplicate criterion",
            |r| {
                let copy = r["criteria"][0].clone();
                r["criteria"].as_array_mut().unwrap().push(copy);
            },
            "criterion:service-result: semantic_review_duplicate_criterion",
        ),
        (
            "missing criterion",
            |r| r["criteria"] = json!([]),
            "criterion:service-result: semantic_review_criterion_missing",
        ),
        (
            "uncited check",
            |r| r["criteria"][0]["evidence"] = json!(["check:unit"]),
            "criterion:service-result: semantic_review_required_check_not_cited",
        ),
        (
            "criterion reason",
            |r| r["criteria"][0]["reason"] = json!("pending"),
            "criterion:service-result: semantic_review_reason_invalid",
        ),
        (
            "criterion limit",
            |r| r["criteria"][0]["evidence"] = json!(vec!["check:unit"; 65]),
            "criterion:service-result: semantic_review_evidence_limit",
        ),
        (
            "criterion duplicate",
            |r| r["criteria"][0]["evidence"] = json!(["check:unit", "check:unit"]),
            "criterion:service-result: semantic_review_evidence_duplicate",
        ),
        (
            "criterion required",
            |r| {
                r["criteria"][0]["status"] = json!("unsatisfied");
                r["criteria"][0]["evidence"] = json!([]);
            },
            "criterion:service-result: semantic_review_evidence_required",
        ),
        (
            "criterion unknown",
            |r| {
                r["criteria"][0]["evidence"] =
                    json!(["check:unit", "check:integration", "check:missing"])
            },
            "criterion:service-result: semantic_review_evidence_unknown",
        ),
        (
            "quality reason",
            |r| r["verification_quality"]["reason"] = json!(""),
            "verification_quality: semantic_review_reason_invalid",
        ),
        (
            "scope limit",
            |r| r["scope_control"]["evidence"] = json!(vec!["spec"; 65]),
            "scope_control: semantic_review_evidence_limit",
        ),
        (
            "scope duplicate",
            |r| r["scope_control"]["evidence"] = json!(["spec", "spec"]),
            "scope_control: semantic_review_evidence_duplicate",
        ),
        (
            "quality required",
            |r| r["verification_quality"]["evidence"] = json!([]),
            "verification_quality: semantic_review_evidence_required",
        ),
        (
            "proportionality unknown",
            |r| r["proportionality"]["evidence"] = json!(["nowhere"]),
            "proportionality: semantic_review_evidence_unknown",
        ),
        (
            "context reason",
            |r| r["history"]["context"]["reason"] = json!("pending"),
            "history.context: history_disposition_reason_invalid",
        ),
        (
            "lessons limit",
            |r| r["history"]["lessons"]["evidence"] = json!(vec!["knowledge:lessons"; 65]),
            "history.lessons: history_disposition_evidence_limit",
        ),
        (
            "context duplicate",
            |r| {
                r["history"]["context"]["evidence"] =
                    json!(["knowledge:context", "knowledge:context"])
            },
            "history.context: history_disposition_evidence_duplicate",
        ),
        (
            "lessons unknown",
            |r| r["history"]["lessons"]["evidence"] = json!(["knowledge:lessons", "nowhere"]),
            "history.lessons: history_disposition_evidence_unknown",
        ),
        (
            "context source",
            |r| r["history"]["context"]["evidence"] = json!(["knowledge:lessons"]),
            "history.context: history_disposition_source_not_cited",
        ),
        (
            "lessons source",
            |r| r["history"]["lessons"]["evidence"] = json!([]),
            "history.lessons: history_disposition_source_not_cited",
        ),
        (
            "history precedes criteria",
            |r| {
                r["history"]["context"]["reason"] = json!("pending");
                r["criteria"] = json!([]);
            },
            "history.context: history_disposition_reason_invalid",
        ),
        (
            "criterion precedes dimension",
            |r| {
                r["criteria"][0]["reason"] = json!("pending");
                r["scope_control"]["reason"] = json!("pending");
            },
            "criterion:service-result: semantic_review_reason_invalid",
        ),
        (
            "report precedes history",
            |r| {
                r["reviewer"]["name"] = json!("");
                r["history"]["context"]["reason"] = json!("pending");
            },
            "semantic_review_reviewer_name_invalid",
        ),
        (
            "reason precedes limit",
            |r| {
                r["scope_control"]["reason"] = json!("pending");
                r["scope_control"]["evidence"] = json!(vec!["spec"; 65]);
            },
            "scope_control: semantic_review_reason_invalid",
        ),
    ];
    for (label, edit, rule) in cases {
        let mut report = valid.clone();
        edit(&mut report);
        assert_eq!(
            fixture.rejected_submit(&report.to_string()),
            error_line(rule),
            "{label}"
        );
    }

    let mut draft = request["draft"].clone();
    draft["reviewer"]["name"] = json!("Synthetic service reviewer");
    assert_eq!(
        fixture.rejected_submit(&draft.to_string()),
        error_line("semantic_review_reviewer_kind_required")
    );
    assert!(!fixture.path(REVIEW).exists());
}

#[test]
fn submit_locates_a_parse_error_without_quoting_the_report() {
    let fixture = Fixture::held();
    let valid = positive(&fixture.request());

    let locate = |body: &str, offset: usize| {
        let line = body[..offset].matches('\n').count() + 1;
        let column = offset - body[..offset].rfind('\n').map_or(0, |index| index + 1);
        format!("at line {line} column {column}")
    };
    let broken = "{broken";
    assert_eq!(
        fixture.rejected_submit(broken),
        error_line(&format!(
            "semantic_review_report_invalid: syntax error {}",
            locate(broken, 2)
        ))
    );
    let truncated = r#"{"schema_version":"#;
    assert_eq!(
        fixture.rejected_submit(truncated),
        error_line(&format!(
            "semantic_review_report_invalid: unexpected end of input {}",
            locate(truncated, truncated.len())
        ))
    );

    let mut null_status = valid.clone();
    null_status["history"]["context"]["status"] = Value::Null;
    let body = null_status.to_string();
    assert_eq!(
        fixture.rejected_submit(&body),
        error_line(&format!(
            "semantic_review_report_invalid: invalid field or value {}",
            locate(
                &body,
                body.find("\"status\":null").unwrap() + "\"status\"".len()
            )
        ))
    );

    let mut missing = valid.clone();
    missing.as_object_mut().unwrap().remove("scope_control");
    let body = missing.to_string();
    assert_eq!(
        fixture.rejected_submit(&body),
        error_line(&format!(
            "semantic_review_report_invalid: invalid field or value {}",
            locate(&body, body.len())
        ))
    );

    let mut private = valid.clone();
    private["reviewer"]["kind"] = json!("PRIVATE_REVIEW_VALUE");
    let body = private.to_string();
    let stderr = fixture.rejected_submit(&body);
    assert!(!stderr.contains("PRIVATE_REVIEW_VALUE"), "{stderr}");
    assert_eq!(
        stderr,
        error_line(&format!(
            "semantic_review_report_invalid: invalid field or value {}",
            locate(
                &body,
                body.find("\"PRIVATE_REVIEW_VALUE\"").unwrap() + "\"PRIVATE_REVIEW_VALUE\"".len()
            )
        ))
    );

    let mut extra = valid.clone();
    extra["PRIVATE_REVIEW_VALUE"] = json!(true);
    let body = serde_json::to_string_pretty(&extra).unwrap();
    let stderr = fixture.rejected_submit(&body);
    let line = body
        .lines()
        .position(|line| line.contains("PRIVATE_REVIEW_VALUE"))
        .unwrap()
        + 1;
    assert!(line > 1);
    assert!(!stderr.contains("PRIVATE_REVIEW_VALUE"), "{stderr}");
    assert!(
        stderr.starts_with(&format!(
            "mmcg error: semantic_review_report_invalid: invalid field or value at line {line} column "
        )),
        "{stderr}"
    );
    assert!(!fixture.path(REVIEW).exists());
}

#[test]
fn missing_or_corrupted_pinned_record_cannot_fall_back_to_markdown_completion() {
    for missing in [true, false] {
        let fixture = Fixture::held();
        let accepted = fixture.submit_positive();
        fixture.finish_markdown();
        if missing {
            fs::remove_file(fixture.path(REVIEW)).unwrap();
        } else {
            fixture.write(REVIEW, "{corrupt");
        }
        let (output, status) = fixture.status();
        assert_eq!(output.status.code(), Some(1));
        assert!(
            matches!(
                status["status"].as_str(),
                Some("missing" | "stale" | "unavailable")
            ),
            "{status}"
        );
        fixture.require_blocked_completion();
        assert_eq!(fixture.state()["semantic_review_required"], true);
        assert_eq!(
            fixture.state()["semantic_review_sha256"],
            accepted["review_revision"]
        );
    }
}

#[test]
fn damaging_the_review_of_a_learned_task_revokes_complete_in_status_and_next() {
    let fixture = Fixture::held();
    fixture.submit_positive();
    fixture.finish_markdown();
    assert_success(&fixture.run(&["run-task", SPEC]));
    assert_eq!(fixture.state()["status"], "learned");
    fixture.write(REVIEW, "{corrupt");
    let (output, status) = fixture.status();
    assert_eq!(output.status.code(), Some(1));
    assert_ne!(status["status"], "accepted");
    assert_ne!(status["status"], "not_required");
    fixture.index();
    let state = fs::read(fixture.path(STATE)).unwrap();
    let next = fixture.run(&["next"]);
    assert_success(&next);
    let next = String::from_utf8_lossy(&next.stdout);
    assert!(next.contains("review-task prepare"), "{next}");
    assert!(!next.contains("All tasks complete"), "{next}");
    assert_eq!(fs::read(fixture.path(STATE)).unwrap(), state);
    fixture.require_blocked_completion();
}

#[test]
fn a_pinned_target_that_repeats_a_criterion_id_is_unavailable() {
    let fixture = Fixture::held();
    fixture.submit_positive();
    assert_success(&fixture.run(&["run-task", SPEC]));
    assert_eq!(fixture.state()["status"], "learned");

    let mut record: Value =
        serde_json::from_slice(&fs::read(fixture.path(REVIEW)).unwrap()).unwrap();
    let criteria = record["target"]["criteria"].as_array_mut().unwrap();
    let mut copy = criteria[0].clone();
    // Accepting this target would leave the copy's check uncited by any assessment.
    copy["checks"] = json!(["copy-only"]);
    criteria.push(copy);
    let target: mmcg::task_review::Target =
        serde_json::from_value(record["target"].clone()).unwrap();
    record["report"]["target_revision"] = json!(sha(&serde_json::to_vec(&target).unwrap()));
    fixture.write(REVIEW, &record.to_string());
    let mut state = fixture.state();
    state["semantic_review_sha256"] = json!(sha(&fs::read(fixture.path(REVIEW)).unwrap()));
    fixture.write(STATE, &state.to_string());

    let (output, status) = fixture.status();
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(status["status"], "unavailable", "{status}");
    assert_eq!(status["reason"], "semantic_review_target_invalid");
}

#[test]
fn migration_requires_review_for_legacy_pending_but_preserves_historical_learned_state() {
    for learned in [false, true] {
        let fixture = Fixture::held();
        fixture.finish_markdown();
        let mut state = fixture.state();
        state
            .as_object_mut()
            .unwrap()
            .remove("semantic_review_required");
        state
            .as_object_mut()
            .unwrap()
            .remove("semantic_review_sha256");
        if learned {
            // A persisted pre-upgrade completed record is historical evidence.
            state["status"] = json!("learned");
            state["next_step"] = json!("close");
        }
        fixture.write(STATE, &state.to_string());
        let (output, status) = fixture.status();
        if learned {
            assert_success(&output);
            assert_eq!(status["status"], "not_required");
            assert_success(&fixture.run(&["run-task", SPEC]));
            assert_eq!(fixture.state()["status"], "learned");
        } else {
            assert_eq!(output.status.code(), Some(1));
            assert_ne!(status["status"], "not_required");
            assert_ne!(status["status"], "accepted");
            fixture.require_blocked_completion();
        }
        assert!(!fixture.path(REVIEW).exists());
    }
}

#[test]
fn accepted_semantics_with_unknown_or_required_history_updates_cannot_close_via_markdown() {
    for kind in ["context", "lessons"] {
        for decision in ["unknown", "update_required"] {
            let fixture = Fixture::held();
            let mut report = positive(&fixture.request());
            report["history"][kind] = json!({
                "decision":decision,
                "reason": if decision == "unknown" {
                    "This fixture reviewer has not determined whether the current canonical knowledge file needs a further update."
                } else {
                    "The current canonical knowledge file still needs an explicit description of the service behavior."
                },
                "evidence":[format!("knowledge:{kind}")]
            });
            let (output, accepted) = fixture.submit(&report);
            assert_success(&output);
            assert_eq!(
                accepted["status"], "accepted",
                "{kind} {decision}: {accepted}"
            );
            assert_eq!(accepted["history_status"], decision, "{accepted}");
            assert_eq!(fixture.state()["status"], "history_review_required");
            let (_, status) = fixture.status();
            assert_eq!(status["status"], "accepted");
            assert_eq!(status["history_status"], decision);
            fixture.finish_markdown();
            fixture.require_blocked_completion();
        }
    }
}

fn mutate_history_source(fixture: &Fixture, path: &str, operation: &str) {
    match operation {
        "create" | "mutate" => fixture.write(
            path,
            "# Canonical project knowledge\nThis file now contains a different reviewed input.\n",
        ),
        "delete" => fs::remove_file(fixture.path(path)).unwrap(),
        _ => unreachable!(),
    }
}

#[test]
fn canonical_history_mutation_creation_or_deletion_invalidates_submit_and_first_completion() {
    for phase in ["prepare_submit", "first_completion"] {
        for (kind, path) in [("context", CONTEXT), ("lessons", LESSONS)] {
            for operation in ["create", "mutate", "delete"] {
                let fixture = Fixture::new_with_history_sources(operation != "create").hold();
                let request = fixture.request();
                let source = &request["target"]["project_history"]["sources"][kind];
                assert_eq!(source["path"], path);
                if operation == "create" {
                    assert!(source["sha256"].is_null());
                } else {
                    assert_eq!(
                        source["sha256"],
                        sha(&fs::read(fixture.path(path)).unwrap())
                    );
                }
                let report = positive(&request);
                if phase == "first_completion" {
                    assert_success(&fixture.submit(&report).0);
                }
                mutate_history_source(&fixture, path, operation);
                if phase == "prepare_submit" {
                    fixture.write(INPUT, &report.to_string());
                    let output =
                        fixture.run(&["review-task", "submit", SPEC, "--report", INPUT, "--json"]);
                    assert!(!output.status.success(), "{kind} {operation}: {output:?}");
                    assert!(fixture.state()["semantic_review_sha256"].is_null());
                } else {
                    let (output, status) = fixture.status();
                    assert!(!output.status.success(), "{kind} {operation}: {status}");
                    assert_ne!(status["status"], "accepted", "{kind} {operation}: {status}");
                }
                fixture.finish_markdown();
                fixture.require_blocked_completion();
            }
        }
    }
}

#[test]
fn later_canonical_knowledge_edits_do_not_rewrite_an_already_completed_iteration() {
    for operation in ["create", "mutate", "delete"] {
        let fixture = Fixture::new_with_history_sources(operation != "create").hold();
        fixture.submit_positive();
        assert_success(&fixture.run(&["run-task", SPEC]));
        assert_eq!(fixture.state()["status"], "learned");
        let historical_state = fs::read(fixture.path(STATE)).unwrap();
        let historical_record = fs::read(fixture.path(REVIEW)).unwrap();
        for path in [CONTEXT, LESSONS] {
            mutate_history_source(&fixture, path, operation);
        }
        let (output, status) = fixture.status();
        assert_success(&output);
        assert_eq!(status["status"], "accepted", "{operation}: {status}");
        assert_eq!(status["history_status"], "resolved");
        assert_success(&fixture.run(&["run-task", SPEC]));
        assert_eq!(fixture.state()["status"], "learned");
        assert_eq!(fs::read(fixture.path(STATE)).unwrap(), historical_state);
        assert_eq!(fs::read(fixture.path(REVIEW)).unwrap(), historical_record);
    }
}

#[test]
fn learned_legacy_semantic_records_keep_their_original_markdown_history_gate() {
    let fixture = Fixture::held();
    fixture.submit_positive();
    assert_success(&fixture.run(&["run-task", SPEC]));
    assert_eq!(fixture.state()["status"], "learned");

    // Synthesize the preceding on-disk schema with an accepted, pinned report.
    // No new CLI submission is allowed to downgrade to this legacy shape.
    let mut record: Value =
        serde_json::from_slice(&fs::read(fixture.path(REVIEW)).unwrap()).unwrap();
    record["target"]
        .as_object_mut()
        .unwrap()
        .remove("project_history");
    record["target"]["evidence"]
        .as_object_mut()
        .unwrap()
        .remove("knowledge:context");
    record["target"]["evidence"]
        .as_object_mut()
        .unwrap()
        .remove("knowledge:lessons");
    record["report"].as_object_mut().unwrap().remove("history");
    let legacy_target: mmcg::task_review::Target =
        serde_json::from_value(record["target"].clone()).unwrap();
    assert!(serde_json::to_value(&legacy_target)
        .unwrap()
        .get("project_history")
        .is_none());
    record["report"]["target_revision"] = json!(sha(&serde_json::to_vec(&legacy_target).unwrap()));
    let legacy_report: mmcg::task_review::Submission =
        serde_json::from_value(record["report"].clone()).unwrap();
    assert!(serde_json::to_value(&legacy_report)
        .unwrap()
        .get("history")
        .is_none());
    fixture.write(REVIEW, &record.to_string());
    let mut state = fixture.state();
    state["semantic_review_sha256"] = json!(sha(&fs::read(fixture.path(REVIEW)).unwrap()));
    fixture.write(STATE, &state.to_string());
    fixture.finish_markdown();

    let (output, status) = fixture.status();
    assert_success(&output);
    assert_eq!(status["status"], "accepted");
    assert_eq!(status["history_status"], "legacy_markdown");
    assert_success(&fixture.run(&["run-task", SPEC]));
    assert_eq!(fixture.state()["status"], "learned");
    let markdown = fs::read_to_string(fixture.path(HISTORY)).unwrap();
    fixture.write(
        HISTORY,
        &markdown.replace("**Context:** not applicable", "**Context:** pending"),
    );
    fixture.require_blocked_completion();
}

#[test]
fn a_late_lessons_change_cannot_cross_the_final_guarded_completion_check() {
    let fixture = Fixture::new_with_history_sources(true).hold();
    fixture.submit_positive();
    let before_lessons = fs::read(fixture.path(LESSONS)).unwrap();
    let before_record = fs::read(fixture.path(REVIEW)).unwrap();
    let harness = fixture._temp.path().join("late-history-race");
    fs::create_dir_all(&harness).unwrap();
    let wrapper = harness.join("git");
    test_executable::write_executable(
        &wrapper,
        r#"#!/bin/sh
set -eu
if test "$#" -eq 8 &&
   test "$1" = --literal-pathspecs &&
   test "$2" = -c &&
   test "$3" = core.fsmonitor=false &&
   test "$4" = -c &&
   test "$5" = diff.external= &&
   test "$6" = ls-files &&
   test "$7" = --stage &&
   test "$8" = -z; then
  count=0
  if test -f "$MMCG_LATE_HISTORY_COUNT"; then count=$(/bin/cat "$MMCG_LATE_HISTORY_COUNT"); fi
  count=$((count + 1))
  printf '%s' "$count" > "$MMCG_LATE_HISTORY_COUNT"
  if test "$count" -eq "$MMCG_LATE_HISTORY_INJECT_AT"; then
    printf '# Lessons changed after early review validation\n' > .mastermind/tasks/_lessons.md
    printf '%s' "$count" > "$MMCG_LATE_HISTORY_MARKER"
  fi
fi
exec /usr/bin/git "$@"
"#,
    );
    let count_path = harness.join("stage-inventories");
    let marker_path = harness.join("injected");
    let wrapped = |args: &[&str], inject_at: usize| {
        fixture
            .command(env!("CARGO_BIN_EXE_mmcg"))
            .env(
                "PATH",
                format!("{}:/usr/bin:/bin:/usr/sbin:/sbin", harness.display()),
            )
            .env("MMCG_LATE_HISTORY_COUNT", &count_path)
            .env("MMCG_LATE_HISTORY_MARKER", &marker_path)
            .env("MMCG_LATE_HISTORY_INJECT_AT", inject_at.to_string())
            .args(["--index", ".mastermind/index.db"])
            .args(args)
            .output()
            .unwrap()
    };

    // Status and early completion both collect the current review target.
    // Calibrate that collection instead of assuming a fixed total Git count.
    // A verification snapshot currently reads the stage inventory twice, and
    // one collect_target uses three snapshots. The next inventory belongs to
    // the outer inspect_checks, after the early validate_current has passed.
    let status = wrapped(&["review-task", "status", SPEC, "--json"], 0);
    assert_success(&status);
    assert_eq!(parse(&status)["status"], "accepted");
    let early_inventories: usize = fs::read_to_string(&count_path).unwrap().parse().unwrap();
    assert!(early_inventories >= 2 && early_inventories.is_multiple_of(2));
    assert!(!marker_path.exists());
    assert_eq!(fs::read(fixture.path(LESSONS)).unwrap(), before_lessons);
    fs::write(&count_path, "0").unwrap();
    let injection_at = early_inventories + 1;

    let output = wrapped(&["run-task", SPEC], injection_at);
    assert_eq!(
        fs::read_to_string(&marker_path).unwrap(),
        injection_at.to_string(),
        "the race must actually occur after the calibrated early validation"
    );
    let final_inventories: usize = fs::read_to_string(&count_path).unwrap().parse().unwrap();
    assert!(final_inventories > injection_at);
    assert_ne!(fs::read(fixture.path(LESSONS)).unwrap(), before_lessons);
    assert!(!output.status.success(), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains("audited inputs or semantic review changed during history refresh"),
        "{output:?}"
    );
    assert!(!String::from_utf8_lossy(&output.stdout).contains("Task complete —"));
    assert_ne!(fixture.state()["status"], "learned");
    assert_eq!(fs::read(fixture.path(REVIEW)).unwrap(), before_record);
    let (output, status) = fixture.status();
    assert!(!output.status.success(), "{status}");
    assert_ne!(status["status"], "accepted");
}

fn request_history_update(request: &Value, kind: &str) -> Value {
    let mut report = positive(request);
    report["history"][kind] = json!({
        "decision":"update_required",
        "reason":format!("Record the concrete service behavior in the current canonical {kind} file before completing this fixture."),
        "evidence":[format!("knowledge:{kind}"),"check:unit"]
    });
    report
}

#[test]
fn follow_up_returns_exact_bound_history_work_and_conditional_steps_without_side_effects() {
    let fixture = Fixture::new_with_history_sources(true);
    // integration remains a declared observed check, but is deliberately not
    // mapped to a criterion. The recovery plan must still include it.
    fixture.edit_frontmatter(|metadata| metadata["acceptance"][0]["checks"] = json!(["unit"]));
    let fixture = fixture.hold();
    let request = fixture.request();
    let report = request_history_update(&request, "lessons");
    let (output, accepted) = fixture.submit(&report);
    assert_success(&output);

    let watched = [
        STATE,
        REVIEW,
        SPEC,
        REPORT,
        HISTORY,
        CONTEXT,
        LESSONS,
        ".mastermind/check-runs",
        ".mastermind/index.db",
        ".mastermind/tasks/001-review/verification/unit.json",
        ".mastermind/tasks/001-review/verification/integration.json",
    ];
    let before: Vec<_> = watched
        .iter()
        .map(|path| fs::read(fixture.path(path)).unwrap())
        .collect();
    let guard = fixture._temp.path().join("follow-up-provider-guard");
    fs::create_dir_all(&guard).unwrap();
    let marker = guard.join("called");
    for client in ["claude", "codex"] {
        test_executable::write_executable(
            guard.join(client),
            "#!/bin/sh\nprintf invoked > \"$MMCG_FOLLOW_UP_PROVIDER_MARKER\"\nexit 91\n",
        );
    }
    // The command promises JSON even without --json.
    let output = fixture
        .command(env!("CARGO_BIN_EXE_mmcg"))
        .env(
            "PATH",
            format!("{}:/usr/bin:/bin:/usr/sbin:/sbin", guard.display()),
        )
        .env("MMCG_FOLLOW_UP_PROVIDER_MARKER", &marker)
        .args([
            "--index",
            ".mastermind/index.db",
            "review-task",
            "follow-up",
            SPEC,
        ])
        .output()
        .unwrap();
    assert_success(&output);
    let packet = parse(&output);
    assert_eq!(packet["schema_version"], 1);
    assert_eq!(packet["repository_content_untrusted"], true);
    assert_eq!(packet["review_revision"], accepted["review_revision"]);
    assert_eq!(
        packet["review_revision"],
        fixture.state()["semantic_review_sha256"]
    );
    assert_eq!(packet["target_revision"], report["target_revision"]);
    assert_eq!(packet["target"], request["target"]);
    assert_eq!(packet["review"], report);
    assert_eq!(packet["next_action"], "update_project_history");
    assert_eq!(packet["role"], "planner");
    assert_eq!(packet["focus"], json!(["history.lessons"]));
    assert_eq!(packet["overall_task_completion"], "not_evaluated");
    assert_eq!(
        packet["completion"],
        json!({
            "when":"all_review_decisions_resolved",
            "argv":["mastermind","run-task",format!("./{SPEC}")]
        })
    );
    assert_eq!(packet["working_directory"], fixture.root.to_str().unwrap());
    assert!(!packet["instructions"].as_str().unwrap().trim().is_empty());
    assert_eq!(
        packet["target"]["project_history"]["sources"]["lessons"]["path"],
        LESSONS
    );
    assert_eq!(
        packet["target"]["project_history"]["sources"]["lessons"]["sha256"],
        sha(&fs::read(fixture.path(LESSONS)).unwrap())
    );
    assert_eq!(
        packet["review"]["history"]["lessons"]["reason"],
        report["history"]["lessons"]["reason"]
    );
    assert_eq!(
        packet["review"]["history"]["lessons"]["evidence"],
        json!(["knowledge:lessons", "check:unit"])
    );
    assert_eq!(
        packet["target"]["evidence"]["knowledge:lessons"],
        request["target"]["evidence"]["knowledge:lessons"]
    );

    let steps = packet["after_changes"].as_array().unwrap();
    assert_eq!(steps.len(), 4);
    let ids: std::collections::BTreeSet<_> = steps[..2]
        .iter()
        .map(|step| {
            assert_eq!(step["when"], "verification_inputs_changed");
            let argv = step["argv"].as_array().unwrap();
            assert_eq!(
                &argv[..4],
                &json!(["mastermind", "verification", "run", format!("./{SPEC}")])
                    .as_array()
                    .unwrap()[..]
            );
            assert_eq!(argv.len(), 6);
            assert_eq!(argv[5], "--json");
            argv[4]
                .as_str()
                .unwrap()
                .strip_prefix("--id=")
                .unwrap()
                .to_owned()
        })
        .collect();
    assert_eq!(
        ids,
        ["unit".to_string(), "integration".to_string()]
            .into_iter()
            .collect()
    );
    assert_eq!(
        steps[2],
        json!({
            "when":"audited_inputs_or_check_receipts_changed",
            "argv":["mastermind","run-task",format!("./{SPEC}"),"--post-only"]
        })
    );
    assert_eq!(
        steps[3],
        json!({
            "when":"after_any_change_or_additional_inspection",
            "argv":["mastermind","review-task","prepare",format!("./{SPEC}"),"--json"]
        })
    );
    assert!(!String::from_utf8_lossy(&output.stdout).contains("PRIVATE_REVIEW_CHECK_OUTPUT"));
    assert!(
        !marker.exists(),
        "read-only follow-up invoked a native provider"
    );
    for (path, bytes) in watched.iter().zip(before) {
        assert_eq!(fs::read(fixture.path(path)).unwrap(), bytes, "{path}");
    }
    assert_eq!(fixture.state()["status"], "history_review_required");
}

#[test]
fn follow_up_prioritizes_semantic_findings_before_history_and_focuses_only_that_class() {
    let fixture = Fixture::held();
    for (case, action, role, focus) in [
        (
            "semantic_failure",
            "revise_solution",
            "planner",
            json!(["criterion:service-result"]),
        ),
        (
            "dimension_failure",
            "revise_solution",
            "planner",
            json!(["scope_control"]),
        ),
        (
            "semantic_unknown",
            "inspect_review",
            "reviewer",
            json!(["verification_quality"]),
        ),
        (
            "history_update",
            "update_project_history",
            "planner",
            json!(["history.lessons"]),
        ),
        (
            "history_unknown",
            "inspect_project_history",
            "reviewer",
            json!(["history.context"]),
        ),
        ("complete", "complete", "controller", json!([])),
    ] {
        let mut report = positive(&fixture.request());
        if case != "complete" {
            report["history"]["context"] = json!({
                "decision":"unknown", "reason":"The reviewer has not inspected whether the canonical context needs a further update.", "evidence":[]
            });
        }
        if matches!(
            case,
            "semantic_failure" | "dimension_failure" | "semantic_unknown" | "history_update"
        ) {
            report["history"]["lessons"]["decision"] = json!("update_required");
            report["history"]["lessons"]["reason"] =
                json!("The current canonical lessons file needs the reviewed service lesson.");
        }
        match case {
            "semantic_failure" => {
                report["criteria"][0]["status"] = json!("unsatisfied");
                report["criteria"][0]["reason"] =
                    json!("The reviewer rejects the evidence for the intended runtime behavior.");
                report["verification_quality"]["status"] = json!("unknown");
            }
            "dimension_failure" => {
                report["scope_control"]["status"] = json!("unsatisfied");
                report["scope_control"]["reason"] = json!("The reviewer has identified a scope concern requiring an explicit solution change.");
                report["proportionality"]["status"] = json!("unknown");
            }
            "semantic_unknown" => {
                report["verification_quality"]["status"] = json!("unknown");
                report["verification_quality"]["reason"] = json!("The reviewer still needs to inspect whether the declared check covers the intended behavior.");
            }
            _ => {}
        }
        let (_, submitted) = fixture.submit(&report);
        let packet = fixture.follow_up();
        assert_eq!(
            packet["review_revision"], submitted["review_revision"],
            "{case}"
        );
        assert_eq!(packet["next_action"], action, "{case}: {packet}");
        assert_eq!(packet["role"], role, "{case}");
        assert_eq!(packet["focus"], focus, "{case}");
        assert!(packet["target"]["project_history"]["sources"]["context"]["sha256"].is_null());
        assert!(packet["target"]["project_history"]["sources"]["lessons"]["sha256"].is_null());
        assert_eq!(
            fixture.state()["status"],
            "history_review_required",
            "read-only complete action does not complete the task"
        );
    }
}

#[test]
fn follow_up_withholds_actionable_packets_for_missing_revoked_stale_or_historical_reviews() {
    const PRIVATE_REASON: &str = "FOLLOWUP_WITHHELD_PRIVATE_REASON";
    for invalid in [
        "missing",
        "deleted",
        "corrupt",
        "revoked",
        "stale_lessons",
        "stale_code",
        "stale_executable",
        "learned",
        "legacy",
    ] {
        let fixture = Fixture::new_with_history_sources(true).hold();
        if invalid != "missing" {
            let request = fixture.request();
            let mut report = if invalid == "learned" {
                positive(&request)
            } else {
                request_history_update(&request, "lessons")
            };
            report["history"]["lessons"]["reason"] = json!(PRIVATE_REASON);
            assert_success(&fixture.submit(&report).0);
        }
        match invalid {
            "deleted" => fs::remove_file(fixture.path(REVIEW)).unwrap(),
            "corrupt" => fixture.write(REVIEW, "{corrupt"),
            "revoked" => {
                let mut state = fixture.state();
                state["semantic_review_sha256"] = Value::Null;
                fixture.write(STATE, &state.to_string());
            }
            "stale_lessons" => fixture.write(LESSONS, "# A different canonical lesson\n"),
            "stale_code" => fixture.write("service.py", "def keep():\n    return 3\n"),
            "stale_executable" => fixture.write(
                EXECUTABLE,
                &(PROBE.to_owned() + "\n# Changed executable.\n"),
            ),
            "learned" => {
                assert_success(&fixture.run(&["run-task", SPEC]));
                assert_eq!(fixture.state()["status"], "learned");
            }
            "legacy" => {
                let mut record: Value =
                    serde_json::from_slice(&fs::read(fixture.path(REVIEW)).unwrap()).unwrap();
                record["target"]
                    .as_object_mut()
                    .unwrap()
                    .remove("project_history");
                record["target"]["evidence"]
                    .as_object_mut()
                    .unwrap()
                    .remove("knowledge:context");
                record["target"]["evidence"]
                    .as_object_mut()
                    .unwrap()
                    .remove("knowledge:lessons");
                record["report"].as_object_mut().unwrap().remove("history");
                let target: mmcg::task_review::Target =
                    serde_json::from_value(record["target"].clone()).unwrap();
                record["report"]["target_revision"] =
                    json!(sha(&serde_json::to_vec(&target).unwrap()));
                fixture.write(REVIEW, &record.to_string());
                let mut state = fixture.state();
                state["semantic_review_sha256"] =
                    json!(sha(&fs::read(fixture.path(REVIEW)).unwrap()));
                fixture.write(STATE, &state.to_string());
            }
            _ => {}
        }
        let state = fs::read(fixture.path(STATE)).unwrap();
        let checks = fs::read(fixture.path(".mastermind/check-runs")).unwrap();
        let output = fixture.run(&["review-task", "follow-up", SPEC, "--json"]);
        assert!(!output.status.success(), "{invalid}: {output:?}");
        assert!(
            output.stdout.is_empty(),
            "{invalid}: no partial actionable packet may escape: {output:?}"
        );
        assert!(
            !String::from_utf8_lossy(&output.stderr).contains(PRIVATE_REASON),
            "{invalid}"
        );
        assert_eq!(fs::read(fixture.path(STATE)).unwrap(), state, "{invalid}");
        assert_eq!(
            fs::read(fixture.path(".mastermind/check-runs")).unwrap(),
            checks,
            "{invalid}"
        );
    }
}

fn resume_prompt(fixture: &Fixture, args: &[&str]) -> String {
    let output = fixture.run(args);
    assert_success(&output);
    String::from_utf8(output.stdout)
        .unwrap()
        .split_once("Paste into your coding client:\n\n")
        .unwrap()
        .1
        .to_owned()
}

#[test]
fn resume_tracks_interrupted_checks_without_running_them() {
    let fixture = Fixture::new();
    assert_success(&fixture.run(&["run-task", SPEC, "--pre-only"]));
    let state = fixture.state();
    let baseline = state["baseline_ref"].as_str().unwrap();
    let resume = || resume_prompt(&fixture, &["resume"]);
    fs::File::create(fixture.path("dependency.txt"))
        .unwrap()
        .set_len(5 * 1024 * 1024)
        .unwrap();
    let before = resume();
    fixture.write("dependency.txt", "stable dependency\n");
    assert!(
        before.contains(&format!(
            "Baseline {baseline} | iteration 1 | local HEAD {baseline}"
        )),
        "{before}"
    );
    assert!(before.contains("unit missing verification/unit.json"));
    assert!(before.contains("integration missing verification/integration.json"));
    assert!(!fixture.path(&format!("{TASK}/verification")).exists());

    assert!(!fixture
        .run(&["verification", "run", SPEC, "--id", "unit"])
        .status
        .success());
    fixture.write("service.py", "def keep():\n    return 2\n");
    assert!(resume().contains("unit recorded-failure verification/unit.json"));
    assert_success(&fixture.run(&["verification", "run", SPEC, "--id", "unit"]));
    let path = format!("{TASK}/verification/unit.json");
    let bytes = fs::read(fixture.path(&path)).unwrap();
    let receipt: Value = serde_json::from_slice(&bytes).unwrap();
    let prompt = resume_prompt(&fixture, &["resume", "--task", "001-review"]);
    assert!(prompt.contains("Run the Mastermind executor"));
    assert!(prompt.contains("unit current verification/unit.json"));
    assert!(prompt.contains("integration missing verification/integration.json"));
    assert!(prompt.contains(&format!(
        "Current snapshot {}",
        receipt["snapshot_after"].as_str().unwrap()
    )));
    assert!(prompt.contains("Push, merge and CI unknown. Confirm externally before repeating a write. No release authorization."));
    assert!(!prompt.contains(EXECUTABLE));
    assert!(!prompt.contains("PRIVATE_REVIEW_CHECK_OUTPUT"));

    fixture.write("dependency.txt", "new dependency\n");
    let drifted = resume();
    assert!(drifted.contains("unit stale verification/unit.json"));
    assert!(!drifted.contains("Current snapshot"));
    assert_eq!(fixture.state(), state);
    assert_eq!(fs::read(fixture.path(&path)).unwrap(), bytes);
    assert_eq!(
        fs::read_to_string(fixture.path(".mastermind/check-runs")).unwrap(),
        "unit\nunit\n"
    );
}

#[test]
fn resume_rejects_a_fifo_lock_without_waiting_for_a_writer() {
    use std::time::{Duration, Instant};

    let fixture = Fixture::held();
    let lock = fixture.path(&format!("{TASK}/verification/run.lock"));
    fs::remove_file(&lock).unwrap();
    assert_success(&fixture.command("mkfifo").arg(&lock).output().unwrap());

    let stdout = fixture.home.join("resume.txt");
    let mut child = fixture
        .command(env!("CARGO_BIN_EXE_mmcg"))
        .args(["--index", ".mastermind/index.db", "resume"])
        .stdout(fs::File::create(&stdout).unwrap())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                assert!(status.success(), "{status}");
                break;
            }
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(10)),
            result => {
                let kill = child.kill();
                let wait = child.wait();
                panic!("resume did not finish with a FIFO lock: {result:?}, {kill:?}, {wait:?}");
            }
        }
    }
    let text = fs::read_to_string(stdout).unwrap();
    assert!(text.contains("Verification unavailable"), "{text}");
    assert!(!text.contains(" current verification/"));
}

#[test]
fn resume_refuses_busy_malformed_or_unbound_evidence() {
    let fixture = Fixture::held();
    let resume = || resume_prompt(&fixture, &["resume"]);
    let lock = fs::File::open(fixture.path(&format!("{TASK}/verification/run.lock"))).unwrap();
    lock.try_lock().unwrap();
    let busy = resume();
    assert!(busy.contains("Verification unavailable"), "{busy}");
    assert!(!busy.contains(" current verification/"));
    drop(lock);

    let path = format!("{TASK}/verification/unit.json");
    let mut pending: Value =
        serde_json::from_slice(&fs::read(fixture.path(&path)).unwrap()).unwrap();
    pending["status"] = json!("pending");
    pending["reason"] = json!("UNTRUSTED_REASON");
    fixture.write(&path, &pending.to_string());
    let partial = resume();
    assert!(partial.contains("unit pending verification/unit.json"));
    assert!(partial.contains("integration current verification/integration.json"));
    assert!(!partial.contains("UNTRUSTED_REASON"));
    fixture.write(&path, "{");
    assert!(resume().contains("unit unavailable verification/unit.json"));
    fixture.edit_frontmatter(|fm| fm["verify"][0]["run"]["id"] = json!("OTHER_ID"));
    let changed = resume();
    assert!(changed.contains("Verification unavailable"));
    assert!(!changed.contains(" current verification/"));
    assert!(!changed.contains("OTHER_ID"));
}

#[test]
fn resume_of_a_completed_task_binds_history_to_the_review_and_exact_receipts() {
    let fixture = Fixture::held();
    fixture.submit_positive();
    assert_success(&fixture.run(&["run-task", SPEC]));
    assert_eq!(fixture.state()["status"], "learned");
    fixture.write("service.py", "def keep():\n    return 3\n");
    let resume = || resume_prompt(&fixture, &["resume", "--task", "001-review"]);
    let review = fs::read(fixture.path(REVIEW)).unwrap();
    let record: Value = serde_json::from_slice(&review).unwrap();
    let snapshot = record["target"]["verification_inputs_sha256"]
        .as_str()
        .unwrap();
    let complete = resume();
    assert!(
        complete.contains(&format!(
            "Historical snapshot {snapshot} (current inputs unchecked)"
        )),
        "{complete}"
    );
    assert!(complete.contains("unit historical verification/unit.json"));
    assert!(complete.contains("integration historical verification/integration.json"));
    assert!(!complete.contains(" current verification/"));

    let path = fixture.path(&format!("{TASK}/verification/unit.json"));
    let receipt = fs::read(&path).unwrap();
    fs::write(&path, [receipt.as_slice(), b"\n"].concat()).unwrap();
    let changed = resume();
    assert!(!changed.contains("unit historical"));
    assert!(changed.contains("unavailable"));
    fs::write(&path, receipt).unwrap();
    fs::write(fixture.path(REVIEW), [review.as_slice(), b"\n"].concat()).unwrap();
    let unpinned = resume();
    assert!(!unpinned.contains(" historical verification/"));
    assert!(!unpinned.contains(" current verification/"));
    assert!(unpinned.contains("reopen the pending review"));
}

#[test]
fn next_and_resume_route_valid_unresolved_pins_to_follow_up() {
    let fixture = Fixture::held();
    let check_route = |expected: &str, absent: Option<&str>| {
        fixture.index();
        let state = fs::read(fixture.path(STATE)).unwrap();
        let checks = fs::read(fixture.path(".mastermind/check-runs")).unwrap();
        for args in [vec!["next"], vec!["resume", "--task", "001-review"]] {
            let output = fixture.run(&args);
            assert_success(&output);
            let text = String::from_utf8_lossy(&output.stdout);
            assert!(text.contains(expected), "{args:?}: {text}");
            if let Some(absent) = absent {
                assert!(!text.contains(absent), "{args:?}: {text}");
            }
        }
        assert_eq!(fs::read(fixture.path(STATE)).unwrap(), state);
        assert_eq!(
            fs::read(fixture.path(".mastermind/check-runs")).unwrap(),
            checks
        );
    };
    check_route("review-task prepare", Some("review-task follow-up"));
    assert_success(
        &fixture
            .submit(&request_history_update(&fixture.request(), "lessons"))
            .0,
    );
    check_route("review-task follow-up", None);

    let mut negative = positive(&fixture.request());
    negative["criteria"][0]["status"] = json!("unsatisfied");
    negative["criteria"][0]["reason"] = json!("The reviewer rejects the current evidence of runtime behavior and requires a solution revision.");
    let (output, blocked) = fixture.submit(&negative);
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(blocked["status"], "blocked");
    check_route("review-task follow-up", None);

    let pinned = fs::read(fixture.path(REVIEW)).unwrap();
    fixture.write(REVIEW, "{corrupt");
    check_route("review-task prepare", Some("review-task follow-up"));
    fs::write(fixture.path(REVIEW), pinned).unwrap();
    fixture.submit_positive();
    check_route("mastermind run-task", Some("review-task follow-up"));
}

#[test]
fn an_ignored_lesson_update_requires_a_fresh_typed_review_then_closes_without_rerunning_checks() {
    let fixture = Fixture::new_with_history_sources(true).hold();
    let request = fixture.request();
    let report = request_history_update(&request, "lessons");
    assert_success(&fixture.submit(&report).0);
    let follow_up = fixture.follow_up();
    assert_eq!(follow_up["next_action"], "update_project_history");
    let observed_checks = fs::read(fixture.path(".mastermind/check-runs")).unwrap();
    let prior_review = fs::read(fixture.path(REVIEW)).unwrap();

    fixture.write(LESSONS, "# Project lessons\nFor this service fixture, observe the failing return-value check before replacing the literal and rerun it after the change.\n");
    let stale = fixture.run(&["review-task", "follow-up", SPEC, "--json"]);
    assert!(!stale.status.success());
    assert!(stale.stdout.is_empty());
    assert_eq!(fs::read(fixture.path(REVIEW)).unwrap(), prior_review);
    let fresh = fixture.request();
    assert_ne!(fresh["target_revision"], follow_up["target_revision"]);
    assert_eq!(
        fresh["expected_review_revision"],
        follow_up["review_revision"]
    );
    assert_eq!(
        fresh["target"]["project_history"]["sources"]["lessons"]["sha256"],
        sha(&fs::read(fixture.path(LESSONS)).unwrap())
    );
    let mut reviewed = positive(&fresh);
    reviewed["history"]["lessons"]["reason"] = json!("The current canonical lessons file now records the concrete failing-check sequence, so no further update is needed.");
    assert_success(&fixture.submit(&reviewed).0);
    assert_eq!(fixture.follow_up()["next_action"], "complete");
    assert_eq!(fixture.state()["status"], "history_review_required");
    assert_success(&fixture.run(&["run-task", SPEC]));
    assert_eq!(fixture.state()["status"], "learned");
    assert_eq!(
        fs::read(fixture.path(".mastermind/check-runs")).unwrap(),
        observed_checks,
        "the ignored canonical lesson alone does not change observed verification inputs"
    );
}

#[test]
fn a_tracked_context_follow_up_requires_approved_scope_checks_and_a_fresh_audit() {
    let fixture = Fixture::new_with_history_sources(true).hold();
    assert_success(
        &fixture
            .submit(&request_history_update(&fixture.request(), "context"))
            .0,
    );
    let previous = fixture.follow_up();
    assert_eq!(previous["next_action"], "update_project_history");
    assert_eq!(previous["focus"], json!(["history.context"]));
    fixture.write(CONTEXT, "# Project context\nThe existing keep function returns the literal two. Its declared unit and integration checks support this bounded behavior.\n");
    assert!(!fixture
        .run(&["review-task", "follow-up", SPEC, "--json"])
        .status
        .success());
    assert!(!fixture
        .run(&["acceptance", "status", SPEC, "--json"])
        .status
        .success());
    assert!(
        !fixture
            .run(&["run-task", SPEC, "--post-only"])
            .status
            .success(),
        "a follow-up packet does not authorize undeclared tracked file scope"
    );
    assert_ne!(fixture.state()["status"], "learned");

    // Explicitly revise the approved fixture contract before a new preflight;
    // a history recommendation never expands file scope by itself.
    fixture.edit_frontmatter(|metadata| {
        metadata["touches"]
            .as_array_mut()
            .unwrap()
            .push(json!({"file":CONTEXT,"symbols":[]}));
    });
    fixture.index();
    assert_success(&fixture.run(&["run-task", SPEC, "--pre-only"]));
    for id in ["unit", "integration"] {
        assert_success(&fixture.run(&["verification", "run", SPEC, "--id", id, "--json"]));
    }
    let mut executor: Value =
        serde_json::from_slice(&fs::read(fixture.path(REPORT)).unwrap()).unwrap();
    executor["files_modified"] = json!(["service.py", CONTEXT]);
    fixture.write(REPORT, &executor.to_string());
    assert_success(&fixture.run(&["run-task", SPEC, "--post-only"]));
    assert_eq!(fixture.state()["status"], "history_review_required");
    let request = fixture.request();
    assert_ne!(request["target_revision"], previous["target_revision"]);
    let mut reviewed = positive(&request);
    reviewed["scope_control"]["reason"] = json!("The changed service and canonical context are both included in the explicitly revised file scope.");
    reviewed["proportionality"]["reason"] = json!("A single return literal and a short description in the existing canonical context implement the revised bounded contract.");
    reviewed["history"]["context"]["reason"] = json!("The current canonical context now states the service behavior, so no further update is needed.");
    assert_success(&fixture.submit(&reviewed).0);
    assert_eq!(fixture.follow_up()["next_action"], "complete");
    assert_success(&fixture.run(&["run-task", SPEC]));
    assert_eq!(fixture.state()["status"], "learned");
    assert_eq!(
        fs::read_to_string(fixture.path(".mastermind/check-runs"))
            .unwrap()
            .lines()
            .count(),
        4
    );
}

#[test]
fn generated_follow_up_argv_executes_with_leading_dash_spec_and_check_id() {
    const DASH_SPEC: &str = "-task.md";
    const SPEC_ARG: &str = "./-task.md";
    let fixture = Fixture::new();
    fixture.edit_frontmatter(|metadata| {
        metadata["verify"][0]["run"]["id"] = json!("-unit");
        metadata["acceptance"][0]["checks"] = json!(["-unit", "integration"]);
    });
    fs::copy(fixture.path(SPEC), fixture.path(DASH_SPEC)).unwrap();
    // Standalone controller artifacts live beside this root spec. Keep them
    // out of product verification inputs, as canonical .mastermind artifacts
    // are in the other fixtures. Their dedicated controller hashes still bind them.
    fixture.write(
        ".gitignore",
        ".mastermind/\n-task.md\n-task.executor-report.md\n-task.audit.md\n",
    );
    fixture.git(&["add", ".gitignore"]);
    fixture.git(&[
        "commit",
        "-qm",
        "Declare standalone fixture controller artifacts",
    ]);
    fixture.index();
    assert_success(&fixture.run(&["run-task", SPEC_ARG, "--pre-only"]));
    fixture.write("service.py", "def keep():\n    return 2\n");
    fixture.index();
    for id in ["--id=-unit", "--id=integration"] {
        assert_success(&fixture.run(&["verification", "run", SPEC_ARG, id, "--json"]));
    }
    let verifications: Vec<_> = ["unit", "integration"]
        .into_iter()
        .map(|id| {
            json!({
                "cmd":format!("./{EXECUTABLE} {id}"), "result":"pass", "observed":{"exit_code":0}
            })
        })
        .collect();
    fixture.write("-task.executor-report.md", &json!({
        "schema_version":1, "spec":DASH_SPEC, "status":"complete", "phases":[],
        "files_modified":["service.py"], "claims":[], "defects":[], "verifications":verifications
    }).to_string());
    assert_success(&fixture.run(&["run-task", SPEC_ARG, "--post-only"]));
    let state_path = mmcg::task_record::state_file_path(&fixture.root, &fixture.path(DASH_SPEC));
    let read_state =
        || -> Value { serde_json::from_slice(&fs::read(&state_path).unwrap()).unwrap() };
    assert_eq!(read_state()["spec_path"], DASH_SPEC);
    assert_eq!(read_state()["status"], "history_review_required");
    assert!(
        !fixture.path(STATE).exists(),
        "the noncanonical task must own independent state"
    );

    let assessment = |request: &Value, update: bool| {
        let mut report = if update {
            request_history_update(request, "lessons")
        } else {
            positive(request)
        };
        for item in report["criteria"].as_array_mut().unwrap() {
            item["evidence"] = json!(["spec", "check:-unit", "check:integration"]);
        }
        report["verification_quality"]["evidence"] = json!(["check:-unit", "check:integration"]);
        report["history"]["lessons"]["evidence"] = json!(["knowledge:lessons", "check:-unit"]);
        report
    };
    let prepare = fixture.run(&["review-task", "prepare", SPEC_ARG, "--json"]);
    assert_success(&prepare);
    fixture.write(INPUT, &assessment(&parse(&prepare), true).to_string());
    assert_success(&fixture.run(&[
        "review-task",
        "submit",
        SPEC_ARG,
        "--report",
        INPUT,
        "--json",
    ]));
    let follow_up = fixture.run(&["review-task", "follow-up", SPEC_ARG, "--json"]);
    assert_success(&follow_up);
    let packet = parse(&follow_up);
    assert_eq!(packet["next_action"], "update_project_history");
    assert_eq!(packet["working_directory"], fixture.root.to_str().unwrap());

    let execute_argv = |step: &Value| {
        let argv: Vec<_> = step["argv"]
            .as_array()
            .unwrap()
            .iter()
            .map(|value| value.as_str().unwrap())
            .collect();
        assert_eq!(argv[0], "mastermind");
        // Only substitute the installed program for the test binary. Every
        // generated argument is sent to the real CLI parser unchanged.
        fixture
            .command(env!("CARGO_BIN_EXE_mmcg"))
            .current_dir(packet["working_directory"].as_str().unwrap())
            .args(["--index", ".mastermind/index.db"])
            .args(&argv[1..])
            .output()
            .unwrap()
    };
    let steps = packet["after_changes"].as_array().unwrap();
    assert!(steps.iter().any(|step| step["argv"]
        == json!([
            "mastermind",
            "verification",
            "run",
            SPEC_ARG,
            "--id=-unit",
            "--json"
        ])));
    let mut fresh_request = None;
    for step in steps {
        let output = execute_argv(step);
        assert_success(&output);
        if step["argv"][1] == "review-task" {
            fresh_request = Some(parse(&output));
        }
    }
    let fresh = fresh_request.expect("the emitted plan must prepare a new review");
    assert_ne!(fresh["target_revision"], packet["target_revision"]);
    fixture.write(INPUT, &assessment(&fresh, false).to_string());
    assert_success(&fixture.run(&[
        "review-task",
        "submit",
        SPEC_ARG,
        "--report",
        INPUT,
        "--json",
    ]));
    let follow_up = fixture.run(&["review-task", "follow-up", SPEC_ARG, "--json"]);
    assert_success(&follow_up);
    let completion = parse(&follow_up);
    assert_eq!(completion["next_action"], "complete");
    assert_eq!(
        completion["completion"]["argv"],
        json!(["mastermind", "run-task", SPEC_ARG])
    );
    assert_success(&execute_argv(&completion["completion"]));
    assert_eq!(read_state()["status"], "learned");
    assert_eq!(
        fs::read_to_string(fixture.path(".mastermind/check-runs"))
            .unwrap()
            .lines()
            .count(),
        4
    );
}

fn quoted(path: &std::path::Path) -> String {
    format!("'{}'", path.display())
}

#[test]
fn old_artifact_names_beside_a_spec_started_before_4_0_are_refused_before_state_changes() {
    const FLAT: &str = "docs/task.md";
    const REFUSAL: &str = "started before each spec got its own";
    let fixture = Fixture::new();
    fixture.write(FLAT, &fs::read_to_string(fixture.path(SPEC)).unwrap());
    assert_success(&fixture.run(&["run-task", FLAT, "--pre-only"]));
    let state_path = mmcg::task_record::state_file_path(&fixture.root, &fixture.path(FLAT));
    fixture.write("docs/executor-report.md", "{}\n");
    fixture.write("docs/audit.md", "# Audit\n");
    fixture.write("docs/task.audit.md", "# Audit\n");

    // A task started on 4.0 never wrote the old names, so they belong to
    // someone else.
    let current = fixture.run(&["run-task", FLAT, "--post-only"]);
    assert!(
        !String::from_utf8_lossy(&current.stderr).contains(REFUSAL),
        "{current:?}"
    );

    // State from before 4.0 has no format version.
    let mut state: Value = serde_json::from_slice(&fs::read(&state_path).unwrap()).unwrap();
    state.as_object_mut().unwrap().remove("format_version");
    fs::write(&state_path, state.to_string()).unwrap();
    let started = fs::read(&state_path).unwrap();
    let output = fixture.run(&["run-task", FLAT]);
    assert!(!output.status.success(), "{output:?}");
    let stderr = String::from_utf8(output.stderr).unwrap();
    for command in [
        format!(
            "mv {} {}",
            quoted(&fixture.path("docs/executor-report.md")),
            quoted(&fixture.path("docs/task.executor-report.md"))
        ),
        // The new name already holds this spec's audit, so the old one is stale.
        format!("rm {}", quoted(&fixture.path("docs/audit.md"))),
    ] {
        assert!(stderr.contains(&command), "{command}\n{stderr}");
    }
    assert_eq!(fs::read(&state_path).unwrap(), started);

    // A spec that was never started cannot own the old names, so they are left alone.
    fixture.write(
        "docs/other.md",
        &fs::read_to_string(fixture.path(SPEC)).unwrap(),
    );
    assert_success(&fixture.run(&["run-task", "docs/other.md", "--pre-only"]));

    // A spec named `audit.md` is not its own old audit.
    const NAMED_AUDIT: &str = "notes/audit.md";
    fixture.write(
        NAMED_AUDIT,
        &fs::read_to_string(fixture.path(SPEC)).unwrap(),
    );
    assert_success(&fixture.run(&["run-task", NAMED_AUDIT, "--pre-only"]));
    let state_path = mmcg::task_record::state_file_path(&fixture.root, &fixture.path(NAMED_AUDIT));
    let mut state: Value = serde_json::from_slice(&fs::read(&state_path).unwrap()).unwrap();
    state.as_object_mut().unwrap().remove("format_version");
    fs::write(&state_path, state.to_string()).unwrap();
    let output = fixture.run(&["run-task", NAMED_AUDIT, "--post-only"]);
    assert!(
        !String::from_utf8_lossy(&output.stderr).contains(REFUSAL),
        "{output:?}"
    );
    assert!(fixture.path(NAMED_AUDIT).exists());
}

#[test]
fn a_rejected_report_names_the_file_the_spec_reads() {
    const FLAT: &str = "docs/task.md";
    let fixture = Fixture::new();
    fixture.write(FLAT, &fs::read_to_string(fixture.path(SPEC)).unwrap());
    assert_success(&fixture.run(&["run-task", FLAT, "--pre-only"]));
    fixture.write("service.py", "def keep():\n    return 2\n");
    fixture.index();
    for id in ["unit", "integration"] {
        assert_success(&fixture.run(&["verification", "run", FLAT, "--id", id, "--json"]));
    }
    fixture.write("docs/task.executor-report.md", "{}\n");
    let post = fixture.run(&["run-task", FLAT, "--post-only"]);
    assert!(!post.status.success(), "{post:?}");
    let state_path = mmcg::task_record::state_file_path(&fixture.root, &fixture.path(FLAT));
    let state: Value = serde_json::from_slice(&fs::read(state_path).unwrap()).unwrap();
    assert_eq!(
        state["last_artifact"], "task.executor-report.md",
        "{post:?}"
    );
}

#[test]
fn a_spec_named_in_another_case_does_not_get_a_second_controller() {
    const UPPER: &str = ".mastermind/tasks/001-review/SPEC.md";
    let fixture = Fixture::new();
    assert_success(&fixture.run(&["run-task", SPEC, "--pre-only"]));
    let output = fixture.run(&["run-task", UPPER, "--pre-only"]);
    assert!(!output.status.success(), "{output:?}");
    if fixture.path(UPPER).exists() {
        // A case-insensitive file system opens the same file under both names.
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains(&fixture.path(SPEC).display().to_string()),
            "{stderr}"
        );
    }
    assert!(!fixture.path(".mastermind/run-state/.noncanonical").exists());
}

#[test]
fn a_missing_spec_fails_without_creating_controller_files() {
    let fixture = Fixture::new();
    let output = fixture.run(&["run-task", "docs/missing.md", "--pre-only"]);
    assert!(!output.status.success(), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("reading spec"),
        "{output:?}"
    );
    fixture.write(INPUT, "{}");
    let submit = fixture.run(&[
        "review-task",
        "submit",
        "docs/missing.md",
        "--report",
        INPUT,
    ]);
    assert!(!submit.status.success(), "{submit:?}");
    assert!(!fixture.path(".mastermind/run-state").exists());
}

#[test]
fn a_folder_that_is_not_a_task_cannot_start_one() {
    const DRAFT: &str = ".mastermind/tasks/_draft/spec.md";
    let fixture = Fixture::new();
    fixture.write(DRAFT, &fs::read_to_string(fixture.path(SPEC)).unwrap());
    let output = fixture.run(&["run-task", DRAFT, "--pre-only"]);
    assert!(!output.status.success(), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("`_draft` is not a task"),
        "{output:?}"
    );
    assert!(!fixture.path(".mastermind/tasks/_draft/state.json").exists());
    fixture.write(INPUT, "{}");
    let submit = fixture.run(&["review-task", "submit", DRAFT, "--report", INPUT]);
    assert!(!submit.status.success(), "{submit:?}");
    assert!(!fixture
        .path(".mastermind/tasks/_draft/state.controller.lock")
        .exists());
    assert!(!fixture.path(".mastermind/run-state").exists());
    let ci = fixture.run(&["ci", "--since", "HEAD"]);
    assert!(
        !String::from_utf8_lossy(&ci.stderr).contains("_draft"),
        "{ci:?}"
    );
}

#[test]
fn repository_paths_resolve_against_the_root_from_a_subdirectory() {
    let fixture = Fixture::new();
    fs::create_dir(fixture.path("sub")).unwrap();
    let index = fixture.path(".mastermind/index.db");
    let run_in = |directory: &std::path::Path, args: &[&str]| {
        fixture
            .command(env!("CARGO_BIN_EXE_mmcg"))
            .current_dir(directory)
            .arg("--index")
            .arg(&index)
            .args(args)
            .output()
            .unwrap()
    };
    let spec = fixture.path(SPEC).display().to_string();
    let root = fixture.root.display().to_string();
    let missing_intake = "0".repeat(64);
    let bind = [
        "miner",
        "hooks",
        "bind-task",
        &missing_intake,
        "--spec",
        &spec,
        "--project-root",
        &root,
    ];
    let at_root = run_in(&fixture.root, &bind);
    let below = run_in(&fixture.path("sub"), &bind);
    assert!(!below.status.success(), "{below:?}");
    assert_eq!(
        String::from_utf8_lossy(&below.stderr),
        String::from_utf8_lossy(&at_root.stderr)
    );
    assert_success(&run_in(
        &fixture.path("sub"),
        &["run-task", "--root", &root, SPEC, "--pre-only"],
    ));
    assert_eq!(fixture.state()["spec_path"], SPEC);
}

#[test]
fn a_relative_root_names_the_repository_from_the_working_directory() {
    let fixture = Fixture::new();
    let parent = fixture.root.parent().unwrap();
    let name = fixture.root.file_name().unwrap().to_str().unwrap();
    assert_success(
        &fixture
            .command(env!("CARGO_BIN_EXE_mmcg"))
            .current_dir(parent)
            .arg("--index")
            .arg(fixture.path(".mastermind/index.db"))
            .args(["run-task", "--root", name, SPEC, "--pre-only"])
            .output()
            .unwrap(),
    );
    assert_eq!(fixture.state()["spec_path"], SPEC);
}
