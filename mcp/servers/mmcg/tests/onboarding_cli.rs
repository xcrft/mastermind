//! Public onboarding in disposable projects, homes and native client fixtures.
//! The fake client only implements MCP management. No model is contacted.
#![cfg(unix)]

#[path = "../src/test_executable.rs"]
mod test_executable;

use serde_json::Value;
use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output};

const CLIENT: &str = r#"#!/bin/sh
if [ "$1" != mcp ]; then printf 'unexpected provider call: %s\n' "$*" >> "$HOME/provider-calls"; exit 91; fi
if [ "$FIXTURE_FORBID_MCP" = 1 ]; then printf 'unexpected native call\n' >> "$HOME/native-calls"; exit 92; fi
state=removed
if [ -f "$0.state" ]; then read -r state < "$0.state" || :; fi
case "$2" in
  get)
    [ "$state" != removed ] || exit 1
    printf '  Scope: User config\n  Type: stdio\n  Command: %s\n  Args: serve\n  Environment:\n    MMCG_PROFILE_CLIENT=%s\n' "$FIXTURE_MMCG" "$state"
    ;;
  list)
    if [ "$state" = removed ]; then printf '[]\n'; exit 0; fi
    printf '[{"name":"mmcg","enabled":true,"transport":{"type":"stdio","command":"%s","args":["serve"],"env":{"MMCG_PROFILE_CLIENT":"%s"},"env_vars":[],"cwd":null}}]\n' "$FIXTURE_MMCG" "$state"
    ;;
  remove) printf 'removed\n' > "$0.state";;
  add)
    for arg in "$@"; do
      [ "$arg" != -- ] || break
      case "$arg" in MMCG_PROFILE_CLIENT=*) audience=${arg#MMCG_PROFILE_CLIENT=}; printf '%s\n' "$audience" > "$0.state";; esac
    done
    if [ "$audience" = claude ]; then
      printf '{"mcpServers":{"mmcg":{"command":"%s","args":["serve"],"env":{"MMCG_PROFILE_CLIENT":"claude"}}}}\n' "$FIXTURE_MMCG" > "$HOME/.claude.json"
    else
      mkdir -p "$HOME/.codex"
      printf '[mcp_servers.mmcg]\ncommand = "%s"\nargs = ["serve"]\n[mcp_servers.mmcg.env]\nMMCG_PROFILE_CLIENT = "codex"\n' "$FIXTURE_MMCG" > "$HOME/.codex/config.toml"
    fi
    ;;
  *) exit 2;;
esac
"#;

struct Fixture {
    _temp: tempfile::TempDir,
    root: PathBuf,
    home: PathBuf,
    bin: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        for name in ["project", "home", "bin"] {
            fs::create_dir(temp.path().join(name)).unwrap();
        }
        let fixture = Self {
            root: temp.path().join("project").canonicalize().unwrap(),
            home: temp.path().join("home").canonicalize().unwrap(),
            bin: temp.path().join("bin").canonicalize().unwrap(),
            _temp: temp,
        };
        fs::write(
            fixture.root.join("module.py"),
            "def welcome(name):\n    return name\n",
        )
        .unwrap();
        fs::write(
            fixture.root.join("CONTEXT.md"),
            "# Context\n\nDecision: keep the user's project context.\n",
        )
        .unwrap();
        let output = fixture
            .command("/usr/bin/git")
            .args(["init", "-q", "--initial-branch=main"])
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        fixture
    }

    fn command(&self, program: &str) -> Command {
        let mut command = Command::new(program);
        command
            .current_dir(&self.root)
            .env_clear()
            .env("PATH", format!("{}:/usr/bin:/bin", self.bin.display()))
            .env("HOME", &self.home)
            .env("USERPROFILE", &self.home)
            .env("CODEX_HOME", self.home.join(".codex"))
            .env("FIXTURE_MMCG", env!("CARGO_BIN_EXE_mmcg"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null");
        command
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command(env!("CARGO_BIN_EXE_mmcg"))
            .args(args)
            .output()
            .unwrap()
    }

    fn success(&self, args: &[&str]) -> Value {
        let output = self.run(args);
        assert!(output.status.success(), "{output:?}");
        serde_json::from_slice(&output.stdout).unwrap_or_else(|error| panic!("{error}: {output:?}"))
    }

    fn client(&self, name: &str) {
        test_executable::write_executable(self.bin.join(name), CLIENT);
    }

    fn no_provider_calls(&self) {
        assert!(!self.home.join("provider-calls").exists());
    }
}

#[test]
fn dry_run_and_unconfigured_status_leave_project_and_home_unchanged() {
    let f = Fixture::new();
    f.client("claude");
    let planned = f.success(&[
        "init",
        "--client",
        "claude",
        "--mining",
        "on",
        "--provider",
        "claude",
        "--dry-run",
        "--json",
    ]);
    assert_eq!(planned["status"], "planned");
    assert_eq!(planned["provider_calls"], false);
    let status = f.success(&["status", "--json"]);
    assert!(status["settings"].is_null());
    assert!(!f.root.join(".mastermind").exists());
    assert_eq!(fs::read_dir(&f.home).unwrap().count(), 0);
    f.no_provider_calls();
}

#[test]
fn local_init_indexes_source_and_context_and_preserves_existing_documents() {
    let f = Fixture::new();
    let context = fs::read(f.root.join("CONTEXT.md")).unwrap();
    fs::write(f.root.join("CLAUDE.md"), "user-owned instructions\n").unwrap();
    let first = f.success(&["init", "--json"]);
    assert_eq!(first["status"], "configured");
    assert_eq!(first["settings"]["mining"], "off");
    assert!(first["settings"]["clients"].as_array().unwrap().is_empty());
    assert!(
        first["observed"]["project"]["index"]["symbol_count"]
            .as_u64()
            .unwrap()
            > 0
    );
    assert_eq!(
        first["observed"]["project"]["index"]["history_freshness"],
        "fresh"
    );
    let settings = fs::read(f.root.join(".mastermind/setup.json")).unwrap();
    f.success(&["init", "--json"]);
    assert_eq!(
        fs::read(f.root.join(".mastermind/setup.json")).unwrap(),
        settings
    );
    assert_eq!(fs::read(f.root.join("CONTEXT.md")).unwrap(), context);
    assert_eq!(
        fs::read_to_string(f.root.join("CLAUDE.md")).unwrap(),
        "user-owned instructions\n"
    );
    for args in [vec!["init"], vec!["status"]] {
        let output = f.run(&args);
        assert!(output.status.success(), "{output:?}");
        assert!(
            !String::from_utf8(output.stdout)
                .unwrap()
                .contains("Restart"),
            "local setup and read-only status must not request a client restart"
        );
    }
    assert_eq!(fs::read_dir(&f.home).unwrap().count(), 0);
}

fn instruction_backups(root: &std::path::Path, file_name: &str) -> Vec<std::path::PathBuf> {
    let mut paths = Vec::new();
    let prefixes = [
        format!("{file_name}.mastermind-backup"),
        format!("{file_name}.mastermind-backup."),
    ];
    for dir in [root, &root.join(".mastermind")] {
        let Ok(entries) = fs::read_dir(dir) else {
            continue;
        };
        for entry in entries {
            let path = entry.unwrap().path();
            let name = path
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("");
            if name == prefixes[0] || name.starts_with(&prefixes[1]) {
                paths.push(path);
            }
        }
    }
    paths.sort();
    paths
}

#[test]
fn workflow_init_adds_and_refreshes_a_managed_block_in_client_instructions() {
    const BEGIN: &str = "<!-- mastermind:workflow:begin";
    let f = Fixture::new();
    f.client("claude");
    f.client("codex");
    fs::write(f.root.join("CLAUDE.md"), "user-owned instructions\n").unwrap();
    // Without the npm wrapper the global workflow step fails. The project
    // scaffold that writes instruction files runs before it.
    let init = || f.run(&["init", "--client", "all", "--workflow", "on", "--json"]);

    init();
    let claude = fs::read_to_string(f.root.join("CLAUDE.md")).unwrap();
    assert!(
        claude.starts_with("user-owned instructions\n\n"),
        "{claude}"
    );
    assert_eq!(claude.matches(BEGIN).count(), 1);
    let agents = fs::read_to_string(f.root.join("AGENTS.md")).unwrap();
    assert!(agents.starts_with("# <PROJECT_NAME>"), "{agents}");
    assert_eq!(agents.matches(BEGIN).count(), 1);
    assert!(
        instruction_backups(&f.root, "CLAUDE.md").is_empty(),
        "appending a managed block must not write a backup"
    );
    assert!(
        instruction_backups(&f.root, "AGENTS.md").is_empty(),
        "writing a new AGENTS.md must not write a backup"
    );

    let stale = format!(
        "{}tail kept\n",
        claude.replace("Use the lightest mode", "Use an old mode")
    );
    fs::write(f.root.join("CLAUDE.md"), &stale).unwrap();
    init();
    assert_eq!(
        fs::read_to_string(f.root.join("CLAUDE.md")).unwrap(),
        format!("{claude}tail kept\n")
    );
    assert_eq!(
        fs::read_to_string(f.root.join("AGENTS.md")).unwrap(),
        agents
    );
    let edited_backup = f.root.join(".mastermind/CLAUDE.md.mastermind-backup");
    assert_eq!(
        instruction_backups(&f.root, "CLAUDE.md"),
        vec![edited_backup.clone()]
    );
    assert_eq!(fs::read_to_string(&edited_backup).unwrap(), stale);
    assert!(instruction_backups(&f.root, "AGENTS.md").is_empty());

    let forced = f.run(&[
        "init",
        "--client",
        "all",
        "--workflow",
        "on",
        "--force",
        "--json",
    ]);
    assert!(
        String::from_utf8_lossy(&forced.stdout).contains("CLAUDE.md replaced (workflow)"),
        "{forced:?}"
    );
    assert_eq!(
        fs::read_to_string(f.root.join("CLAUDE.md")).unwrap(),
        agents
    );
    let latest = f
        .root
        .join(".mastermind/CLAUDE.md.mastermind-backup.latest");
    assert_eq!(
        instruction_backups(&f.root, "CLAUDE.md"),
        vec![edited_backup.clone(), latest.clone()]
    );
    assert_eq!(fs::read_to_string(&edited_backup).unwrap(), stale);
    assert_eq!(
        fs::read_to_string(&latest).unwrap(),
        format!("{claude}tail kept\n")
    );
    let forced_out = String::from_utf8_lossy(&forced.stdout);
    assert!(
        forced_out.contains("(oldest)") && forced_out.contains("(latest)"),
        "force after a prior backup must name both copies: {forced:?}"
    );
}

#[test]
fn default_init_text_names_the_backup_copies_that_were_kept() {
    let f = Fixture::new();
    f.client("claude");
    fs::write(f.root.join("CLAUDE.md"), "user-owned instructions\n").unwrap();
    let init = || f.run(&["init", "--client", "claude", "--workflow", "on", "--json"]);
    init();
    let claude = fs::read_to_string(f.root.join("CLAUDE.md")).unwrap();
    let stale = claude.replace("Use the lightest mode", "Use an old mode");
    fs::write(f.root.join("CLAUDE.md"), &stale).unwrap();
    init();
    let forced = f.run(&["init", "--client", "claude", "--workflow", "on", "--force"]);
    // The cargo-built binary has no npm workflow bundle, so the global
    // workflow step can fail after the project scaffold has already run.
    let stdout = String::from_utf8_lossy(&forced.stdout);
    assert!(
        stdout.contains("(oldest)") && stdout.contains("(latest)"),
        "default text should name both copies: {forced:?}"
    );
    assert!(
        stdout.contains("CLAUDE.md.mastermind-backup"),
        "default text should name the backup path: {forced:?}"
    );
    assert!(
        !stdout.trim_start().starts_with('{'),
        "this is the default text path, not --json: {forced:?}"
    );
}

#[test]
fn workflow_init_replaces_an_unmarked_section_from_an_older_release_and_says_so() {
    let f = Fixture::new();
    f.client("claude");
    let older =
        "# Project\n\n## Mastermind workflow\n\nOld rules from 3.x.\n\n## Team rules\nkept\n";
    fs::write(f.root.join("CLAUDE.md"), older).unwrap();

    let init = f.run(&["init", "--client", "claude", "--workflow", "on"]);
    let stdout = String::from_utf8_lossy(&init.stdout);
    assert!(
        stdout.contains("Warning: CLAUDE.md: replaced the workflow section"),
        "{init:?}"
    );
    let claude = fs::read_to_string(f.root.join("CLAUDE.md")).unwrap();
    assert!(
        claude.starts_with("# Project\n\n<!-- mastermind:workflow:begin"),
        "{claude}"
    );
    assert!(claude.ends_with("<!-- mastermind:workflow:end -->\n\n## Team rules\nkept\n"));
    assert!(!claude.contains("Old rules from 3.x."));
    let backup = f.root.join(".mastermind/CLAUDE.md.mastermind-backup");
    let latest = f
        .root
        .join(".mastermind/CLAUDE.md.mastermind-backup.latest");
    assert_eq!(
        instruction_backups(&f.root, "CLAUDE.md"),
        vec![backup.clone()]
    );
    assert_eq!(fs::read_to_string(&backup).unwrap(), older);
    assert!(!f.root.join("CLAUDE.md.mastermind-backup").exists());

    let stale = claude.replace("Use the lightest mode", "Use an old mode");
    fs::write(f.root.join("CLAUDE.md"), &stale).unwrap();
    // The cargo-built binary has no npm workflow bundle, so this init fails
    // the global workflow step after the project scaffold, as the first call
    // does. The managed block is still refreshed.
    f.run(&["init", "--client", "claude", "--workflow", "on"]);
    assert_eq!(
        instruction_backups(&f.root, "CLAUDE.md"),
        vec![backup.clone(), latest.clone()]
    );
    assert_eq!(fs::read_to_string(&backup).unwrap(), older);
    assert_eq!(fs::read_to_string(&latest).unwrap(), stale);
    assert_eq!(
        fs::read_to_string(f.root.join("CLAUDE.md")).unwrap(),
        claude
    );

    f.run(&[
        "init",
        "--client",
        "claude",
        "--workflow",
        "on",
        "--force",
        "--json",
    ]);
    assert_eq!(
        instruction_backups(&f.root, "CLAUDE.md"),
        vec![backup.clone(), latest.clone()]
    );
    assert_eq!(fs::read_to_string(&backup).unwrap(), older);
    assert_eq!(fs::read_to_string(&latest).unwrap(), claude);
}

#[test]
fn template_written_instruction_files_reach_the_draft_and_oversized_ones_warn() {
    let f = Fixture::new();
    f.client("claude");
    f.client("codex");
    fs::write(f.root.join("CLAUDE.md"), "user-owned instructions\n").unwrap();
    let agents = fs::File::create(f.root.join("AGENTS.md")).unwrap();
    agents.set_len(4 * 1024 * 1024 + 1).unwrap();
    drop(agents);

    let init = f.run(&["init", "--client", "all", "--workflow", "on", "--json"]);
    let report = String::from_utf8_lossy(&init.stdout);
    assert!(report.contains("AGENTS.md left unchanged"), "{init:?}");
    assert!(
        report.contains("CLAUDE.md workflow block updated"),
        "{init:?}"
    );

    fs::remove_file(f.root.join("AGENTS.md")).unwrap();
    f.run(&[
        "init",
        "--client",
        "all",
        "--workflow",
        "on",
        "--force",
        "--draft-with",
        "claude",
    ]);
    // The fake client fails the draft call. Its arguments name the files that
    // still hold template placeholders: the forced CLAUDE.md and the new AGENTS.md.
    let calls = fs::read_to_string(f.home.join("provider-calls")).unwrap();
    assert!(
        calls.contains("CLAUDE.md`: replace the <PLACEHOLDER>"),
        "{calls}"
    );
    assert!(
        calls.contains("AGENTS.md`: replace the <PLACEHOLDER>"),
        "{calls}"
    );
}

#[test]
fn doctor_checks_the_instruction_files_of_the_saved_clients() {
    let f = Fixture::new();
    f.client("claude");
    fs::write(f.root.join("AGENTS.md"), "# Hand-written Codex rules\n").unwrap();
    f.run(&["init", "--client", "claude", "--workflow", "on", "--json"]);

    let output = f.run(&["doctor", "--json"]);
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    let checks = report["checks"].as_array().unwrap();
    let names: Vec<_> = checks.iter().map(|check| &check["name"]).collect();
    assert!(names.contains(&&Value::from("CLAUDE.md")), "{names:?}");
    assert!(!names.contains(&&Value::from("AGENTS.md")), "{names:?}");
    let claude = checks
        .iter()
        .find(|check| check["name"] == "CLAUDE.md")
        .unwrap();
    assert_eq!(claude["status"], "ok", "{claude}");
}

#[test]
fn explicit_capture_registers_audience_without_claiming_activation_or_profile_access() {
    let f = Fixture::new();
    f.client("codex");
    let first = f.success(&[
        "init",
        "--client",
        "codex",
        "--mining",
        "capture",
        "--profile-access",
        "off",
        "--no-global",
        "--json",
    ]);
    let client = &first["observed"]["clients"][0];
    assert_eq!(client["mcp"]["status"], "configured");
    assert_eq!(client["hooks"]["capture"]["status"], "enabled");
    assert_eq!(client["hooks"]["activation"]["status"], "not_observed");
    assert_eq!(client["profile_access"]["allowed"], false);
    assert!(!f.root.join("CLAUDE.md").exists());
    assert!(!f.root.join("AGENTS.md").exists());
    let hooks = fs::read(f.root.join(".codex/hooks.json")).unwrap();
    let second = f.success(&["init", "--json"]);
    assert_eq!(first["settings"], second["settings"]);
    assert_eq!(
        first["observed"]["clients"][0]["hooks"]["capture"]["generation"],
        second["observed"]["clients"][0]["hooks"]["capture"]["generation"]
    );
    assert_eq!(fs::read(f.root.join(".codex/hooks.json")).unwrap(), hooks);
    for (args, restart) in [(vec!["init"], true), (vec!["status"], false)] {
        let output = f.run(&args);
        assert!(output.status.success(), "{output:?}");
        assert_eq!(
            String::from_utf8(output.stdout)
                .unwrap()
                .contains("Restart"),
            restart,
            "{args:?}"
        );
    }
    f.success(&["init", "--refiner", "on", "--provider", "claude", "--json"]);
    let disabled = f.success(&["init", "--mining", "off", "--json"]);
    assert_eq!(disabled["settings"]["refiner"], false);
    assert_eq!(
        disabled["observed"]["clients"][0]["hooks"]["capture"]["enabled"],
        false
    );
    f.no_provider_calls();
}

#[test]
fn optional_git_seed_failure_is_visible_without_failing_setup() {
    let f = Fixture::new();
    f.client("codex");
    let report = f.success(&["init", "--client", "codex", "--no-global", "--json"]);
    assert_eq!(report["status"], "configured");
    let step = report["steps"]
        .as_array()
        .unwrap()
        .iter()
        .find(|step| step["component"] == "profile.git")
        .unwrap();
    assert_eq!(step["status"], "degraded");
    assert_eq!(step["detail"]["status"], "unavailable");
    assert!(step["detail"]["reason"].as_str().is_some());
    assert_eq!(
        report["observed"]["clients"][0]["profile_access"]["allowed"],
        true
    );
    let output = f.run(&["init"]);
    assert!(output.status.success(), "{output:?}");
    assert!(String::from_utf8(output.stdout)
        .unwrap()
        .contains("degraded  profile.git"));
    f.no_provider_calls();
}

#[test]
fn first_init_uses_the_active_client_and_arms_personalization_without_inference() {
    let f = Fixture::new();
    f.client("claude");
    f.client("codex");
    let output = f
        .command(env!("CARGO_BIN_EXE_mmcg"))
        .env("CODEX_THREAD_ID", "native-thread")
        .args(["init", "--json"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let first: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(first["settings"]["clients"], serde_json::json!(["codex"]));
    assert_eq!(first["settings"]["mining"], "task");
    assert!(first["settings"]["provider"].is_null());
    assert_eq!(first["settings"]["profile_access"], true);
    assert_eq!(
        first["observed"]["clients"][0]["profile_access"]["allowed"],
        true
    );
    assert_eq!(
        first["observed"]["clients"][0]["hooks"]["activation"]["status"],
        "not_observed"
    );
    let settings = fs::read(f.root.join(".mastermind/setup.json")).unwrap();
    f.success(&["init", "--json"]);
    assert_eq!(
        fs::read(f.root.join(".mastermind/setup.json")).unwrap(),
        settings
    );
    f.no_provider_calls();
}

#[test]
fn first_init_detects_an_installed_client_and_preserves_explicit_opt_outs() {
    let f = Fixture::new();
    f.client("codex");
    let first = f.success(&[
        "init",
        "--mining",
        "capture",
        "--profile-access",
        "off",
        "--json",
    ]);
    assert_eq!(first["settings"]["clients"], serde_json::json!(["codex"]));
    assert_eq!(first["settings"]["mining"], "capture");
    assert_eq!(first["settings"]["profile_access"], false);
    assert_eq!(
        first["settings"],
        f.success(&["init", "--json"])["settings"]
    );
    f.no_provider_calls();
}

#[test]
fn partial_setup_retries_saved_client_selection_after_client_installation() {
    let f = Fixture::new();
    let output = f.run(&["init", "--client", "claude", "--no-global", "--json"]);
    assert!(!output.status.success());
    let failed: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(failed["status"], "incomplete");
    assert!(f.root.join(".mastermind/setup.json").exists());
    f.client("claude");
    let retried = f.success(&["init", "--json"]);
    assert_eq!(retried["settings"]["clients"][0], "claude");
    assert_eq!(
        retried["observed"]["clients"][0]["mcp"]["status"],
        "configured"
    );
    f.no_provider_calls();
}

#[test]
fn repeated_init_preserves_a_stopped_worker_budget_and_explicit_start_renews_it() {
    let f = Fixture::new();
    f.client("claude");
    let first = f.success(&[
        "init",
        "--client",
        "claude",
        "--mining",
        "on",
        "--provider",
        "claude",
        "--max-calls",
        "2",
        "--max-runtime",
        "60",
        "--no-global",
        "--json",
    ]);
    let initial = &first["observed"]["clients"][0]["hooks"]["mining"]["run"];
    assert!(initial["run_id"].is_string());
    f.success(&["miner", "stop", "--json"]);
    let repeated = f.success(&["init", "--json"]);
    let after = &repeated["observed"]["clients"][0]["hooks"]["mining"]["run"];
    assert_eq!(initial["run_id"], after["run_id"]);
    assert_eq!(initial["attempts"], after["attempts"]);
    let restart = f.success(&["miner", "start", "--json"]);
    assert_ne!(
        restart["steps"][0]["detail"]["run"]["run_id"],
        initial["run_id"]
    );
    f.success(&["miner", "stop", "--json"]);
    let capture = f.success(&["init", "--mining", "capture", "--json"]);
    let hooks = &capture["observed"]["clients"][0]["hooks"];
    assert_eq!(hooks["pipeline"]["requested_mode"], "capture");
    assert_eq!(hooks["pipeline"]["analysis_requested"], false);
    assert_eq!(
        hooks["mining"]["run"]["run_id"],
        restart["steps"][0]["detail"]["run"]["run_id"]
    );
    assert!(!hooks["warnings"]
        .as_array()
        .unwrap()
        .iter()
        .any(|warning| warning == "managed_miner_not_running"));
    let status = f.run(&["status"]);
    assert!(status.status.success(), "{status:?}");
    let text = String::from_utf8(status.stdout).unwrap();
    assert!(text.contains("semantic analysis not requested"), "{text}");
    assert!(text.contains("events"), "{text}");
    f.no_provider_calls();
}

#[test]
fn failed_client_removal_stays_pending_and_reader_access_is_revoked_independently() {
    let f = Fixture::new();
    f.client("claude");
    f.success(&[
        "init",
        "--client",
        "claude",
        "--profile-access",
        "on",
        "--no-global",
        "--json",
    ]);
    let hooks = f.root.join(".claude/settings.local.json");
    let original = fs::read(&hooks).unwrap();
    fs::write(&hooks, "invalid JSON").unwrap();
    let removed = f.run(&["init", "--client", "none", "--json"]);
    assert!(!removed.status.success());
    let report: Value = serde_json::from_slice(&removed.stdout).unwrap();
    assert_eq!(report["settings"]["pending_removals"][0], "claude");
    assert_eq!(
        report["observed"]["clients"][0]["profile_access"]["allowed"],
        false
    );
    fs::write(hooks, original).unwrap();
    let retried = f.success(&["init", "--json"]);
    assert!(retried["settings"]["pending_removals"]
        .as_array()
        .unwrap()
        .is_empty());
    let readiness = f.success(&["miner", "hooks", "status", "--client", "claude"]);
    assert_eq!(readiness["readiness"]["capture"]["enabled"], false);
    f.no_provider_calls();
}

#[test]
fn status_reads_registrations_without_executing_a_native_client_or_server() {
    let f = Fixture::new();
    f.client("claude");
    f.success(&["init", "--client", "claude", "--no-global", "--json"]);
    let config = fs::read(f.home.join(".claude.json")).unwrap();
    let output = f
        .command(env!("CARGO_BIN_EXE_mmcg"))
        .env("FIXTURE_FORBID_MCP", "1")
        .args(["status", "--json"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["clients"][0]["mcp"]["status"], "configured");
    assert!(!f.home.join("native-calls").exists());
    assert_eq!(fs::read(f.home.join(".claude.json")).unwrap(), config);
    f.no_provider_calls();
}

#[test]
fn failed_file_commits_do_not_report_a_successful_index_build() {
    let f = Fixture::new();
    f.success(&["init", "--json"]);
    let connection = rusqlite::Connection::open(f.root.join(".mastermind/mmcg.db")).unwrap();
    connection.execute_batch("CREATE TRIGGER fixture_block_symbols BEFORE INSERT ON symbols BEGIN SELECT RAISE(FAIL, 'fixture persistence failure'); END").unwrap();
    fs::write(
        f.root.join("module.py"),
        "def changed_source(value):\n    return value + 1\n",
    )
    .unwrap();
    let output = f.run(&["init", "--json"]);
    assert!(!output.status.success());
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["status"], "incomplete");
    assert_eq!(report["steps"][0]["status"], "failed");
    assert!(
        report["steps"][0]["detail"]["index_stats"]["failed"]
            .as_u64()
            .unwrap()
            > 0
    );
    connection
        .execute_batch("DROP TRIGGER fixture_block_symbols")
        .unwrap();
    f.success(&["init", "--json"]);
}

impl Fixture {
    fn setup_json(&self) -> Option<Value> {
        let bytes = fs::read(self.root.join(".mastermind/setup.json")).ok()?;
        Some(serde_json::from_slice(&bytes).unwrap())
    }

    fn init_budgets(&self, flags: &[&str]) -> Output {
        let mut args = vec!["init", "--client", "none"];
        args.extend(flags);
        args.push("--json");
        self.run(&args)
    }
}

#[test]
fn init_stores_the_total_byte_budgets_and_never_the_default() {
    let f = Fixture::new();
    for (flags, key) in [
        (
            ["--worktree-max-total-bytes", "33554432"],
            "worktree_max_total_bytes",
        ),
        (
            ["--snapshot-max-total-bytes", "33554432"],
            "snapshot_max_total_bytes",
        ),
    ] {
        let output = f.init_budgets(&flags);
        assert!(output.status.success(), "{output:?}");
        assert!(f.setup_json().unwrap().get(key).is_none(), "{key}");
    }
    let output = f.init_budgets(&[
        "--worktree-max-total-bytes",
        "1",
        "--snapshot-max-total-bytes",
        "1073741824",
    ]);
    assert!(output.status.success(), "{output:?}");
    let setup = f.setup_json().unwrap();
    assert_eq!(setup["worktree_max_total_bytes"], 1);
    assert_eq!(setup["snapshot_max_total_bytes"], 1_073_741_824u64);
}

#[test]
fn a_repeated_init_changes_only_the_budget_it_is_given() {
    let f = Fixture::new();
    let output = f.init_budgets(&[
        "--worktree-max-total-bytes",
        "67108864",
        "--snapshot-max-total-bytes",
        "50331648",
    ]);
    assert!(output.status.success(), "{output:?}");
    let output = f.init_budgets(&["--snapshot-max-total-bytes", "100663296"]);
    assert!(output.status.success(), "{output:?}");
    let setup = f.setup_json().unwrap();
    assert_eq!(setup["worktree_max_total_bytes"], 67_108_864);
    assert_eq!(setup["snapshot_max_total_bytes"], 100_663_296);
    let output = f.init_budgets(&["--worktree-max-total-bytes", "33554432"]);
    assert!(output.status.success(), "{output:?}");
    let setup = f.setup_json().unwrap();
    assert!(setup.get("worktree_max_total_bytes").is_none());
    assert_eq!(setup["snapshot_max_total_bytes"], 100_663_296);
}

#[test]
fn init_rejects_total_byte_budgets_outside_one_to_one_gibibyte() {
    let f = Fixture::new();
    for flag in ["--worktree-max-total-bytes", "--snapshot-max-total-bytes"] {
        for value in ["0", "-1", "1073741825", "18446744073709551616", "abc"] {
            let output = f.init_budgets(&[&format!("{flag}={value}")]);
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(!output.status.success(), "{flag}={value}: {output:?}");
            assert!(
                stderr.contains(&format!("invalid value '{value}' for '{flag} <")),
                "{flag}={value}: {stderr}"
            );
            if matches!(value, "0" | "1073741825") {
                assert!(
                    stderr.contains(&format!("{value} is not in 1..=1073741824")),
                    "{flag}={value}: {stderr}"
                );
            }
            assert!(f.setup_json().is_none(), "{flag}={value}");
        }
    }
}

#[test]
fn init_help_names_both_total_byte_budgets() {
    let f = Fixture::new();
    let output = f.run(&["init", "--help"]);
    let help = String::from_utf8_lossy(&output.stdout);
    assert!(help.contains("--worktree-max-total-bytes"), "{help}");
    assert!(help.contains("--snapshot-max-total-bytes"), "{help}");
}

#[test]
fn revoking_profile_access_converts_a_format_one_store_with_replacement_records() {
    let f = Fixture::new();
    let output = f.run(&["miner", "access", "grant", "--client", "codex"]);
    assert!(output.status.success(), "{output:?}");
    let store = f.home.join(".mastermind/style.db");
    rusqlite::Connection::open(&store)
        .unwrap()
        .execute_batch(
            "CREATE TABLE feedback_supersession (old_key TEXT PRIMARY KEY, new_key TEXT NOT NULL,
                old_revision TEXT NOT NULL, new_revision TEXT NOT NULL, reviewed_at INTEGER NOT NULL);
             INSERT INTO feedback_supersession VALUES ('old','new','a','b',0);
             PRAGMA user_version=1;",
        )
        .unwrap();
    let listed = f.run(&["miner", "access", "list"]);
    assert!(!listed.status.success(), "{listed:?}");
    assert!(
        String::from_utf8_lossy(&listed.stderr).contains("next automatic profile refresh"),
        "{listed:?}"
    );

    let revoked = f.run(&["miner", "access", "revoke", "--client", "codex"]);
    assert!(revoked.status.success(), "{revoked:?}");
    let version: i64 = rusqlite::Connection::open(&store)
        .unwrap()
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    assert_eq!(version, 2);
    let listed = f.run(&["miner", "access", "list"]);
    assert!(listed.status.success(), "{listed:?}");
    assert_eq!(
        String::from_utf8_lossy(&listed.stdout),
        "No profile access grants.\n"
    );
}
