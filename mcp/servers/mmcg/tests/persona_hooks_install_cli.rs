//! Native hook setup is exercised only in isolated projects and homes.
#![cfg(unix)]

use serde_json::{json, Value};
use std::collections::HashSet;
use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output};

#[path = "../src/test_executable.rs"]
mod test_executable;

struct Fixture {
    _temp: tempfile::TempDir,
    home: PathBuf,
    project: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("home");
        let project = temp.path().join("project's $literal `name`");
        fs::create_dir(&home).unwrap();
        fs::create_dir(&project).unwrap();
        Self {
            _temp: temp,
            home,
            project: project.canonicalize().unwrap(),
        }
    }

    fn run(&self, client: &str, extra: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_mmcg"))
            .current_dir(&self.project)
            .env_clear()
            .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
            .env("HOME", &self.home)
            .env("USERPROFILE", &self.home)
            .env("CODEX_HOME", self.home.join("custom-codex"))
            .args([
                "miner",
                "hooks",
                "setup",
                "--client",
                client,
                "--project-root",
                self.project.to_str().unwrap(),
            ])
            .args(extra)
            .output()
            .unwrap()
    }

    fn success(&self, client: &str, extra: &[&str]) -> Value {
        let output = self.run(client, extra);
        assert!(output.status.success(), "{output:?}");
        serde_json::from_slice(&output.stdout).unwrap()
    }

    fn config(&self, client: &str) -> PathBuf {
        self.project.join(match client {
            "claude" => ".claude/settings.local.json",
            "codex" => ".codex/hooks.json",
            _ => unreachable!(),
        })
    }
}

#[test]
fn dry_run_and_missing_removal_do_not_create_configuration() {
    let fixture = Fixture::new();
    for client in ["claude", "codex"] {
        let result = fixture.success(client, &[]);
        assert_eq!(result["written"], false);
        assert_eq!(result["client"], client);
        assert!(result["events"].as_array().unwrap().len() >= 9);
        assert!(!fixture.config(client).exists());
        fixture.success(client, &["--remove", "--write"]);
        assert!(!fixture.config(client).exists());
    }
    assert!(!fixture.home.join(".claude").exists());
    assert!(!fixture.home.join("custom-codex").exists());
}

#[test]
fn generated_hooks_have_distinct_user_visible_labels() {
    let fixture = Fixture::new();
    for client in ["claude", "codex"] {
        let preview = fixture.success(client, &[]);
        let hooks = preview["hook_config"]["hooks"].as_object().unwrap();
        let labels = hooks
            .values()
            .map(|groups| groups[0]["hooks"][0]["statusMessage"].as_str().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(labels.len(), preview["events"].as_array().unwrap().len());
        assert!(labels.iter().all(|label| label.starts_with("Mastermind: ")));
        assert_eq!(
            labels.len(),
            labels.iter().copied().collect::<HashSet<_>>().len()
        );
        assert_eq!(
            hooks.get("UserPromptSubmit").unwrap()[0]["hooks"][0]["statusMessage"],
            "Mastermind: Capture user prompt"
        );
    }

    let refining = fixture.success("codex", &["--refiner-provider", "claude"]);
    assert_eq!(
        refining["hook_config"]["hooks"]["UserPromptSubmit"][0]["hooks"][0]["statusMessage"],
        "Mastermind: Refine and capture user prompt"
    );
}

#[test]
fn setup_replaces_previous_owned_labels_without_duplicating_hooks() {
    let fixture = Fixture::new();
    let path = fixture.config("codex");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let preview = fixture.success("codex", &[]);
    let mut previous = preview["hook_config"].clone();
    for groups in previous["hooks"].as_object_mut().unwrap().values_mut() {
        groups[0]["hooks"][0]["statusMessage"] = json!("Saving Mastermind interaction evidence");
    }
    fs::write(&path, serde_json::to_vec_pretty(&previous).unwrap()).unwrap();

    assert_eq!(fixture.success("codex", &["--write"])["written"], true);
    let updated: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(updated, preview["hook_config"]);
    assert_eq!(fixture.success("codex", &["--write"])["written"], false);
}

#[test]
fn installation_preserves_other_hooks_is_idempotent_and_removes_only_owned_entries() {
    let fixture = Fixture::new();
    for client in ["claude", "codex"] {
        let path = fixture.config(client);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let original = json!({
            "description": "Keep this workspace setting",
            "hooks": {
                "PreToolUse": [{"matcher":"Bash", "hooks":[
                    {"type":"command", "command":"printf unrelated", "timeout":9}
                ]}],
                "CustomEvent": [{"hooks":[{"type":"command", "command":"custom"}]}]
            }
        });
        fs::write(&path, serde_json::to_vec_pretty(&original).unwrap()).unwrap();
        let result = fixture.success(client, &["--write"]);
        assert_eq!(result["written"], true);
        assert_eq!(result["scope"], "project");
        let first = fs::read(&path).unwrap();
        let installed: Value = serde_json::from_slice(&first).unwrap();
        assert_eq!(installed["description"], original["description"]);
        assert_eq!(
            installed["hooks"]["PreToolUse"][0],
            original["hooks"]["PreToolUse"][0]
        );
        assert_eq!(
            installed["hooks"]["CustomEvent"],
            original["hooks"]["CustomEvent"]
        );
        assert!(installed["hooks"]["UserPromptSubmit"].is_array());
        if client == "codex" {
            assert!(installed["hooks"]["Interrupt"].is_array());
            assert!(installed["hooks"]["PostToolUseFailure"].is_null());
            assert_eq!(result["requires_client_trust"], true);
        } else {
            assert!(installed["hooks"]["PostToolUseFailure"].is_array());
            assert!(installed["hooks"]["Interrupt"].is_null());
        }
        let again = fixture.success(client, &["--write"]);
        assert_eq!(again["written"], false);
        assert_eq!(fs::read(&path).unwrap(), first);
        fixture.success(client, &["--remove", "--write"]);
        let removed: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(removed, original);
        assert_eq!(
            fixture.success(client, &["--remove", "--write"])["written"],
            false
        );
    }
}

#[test]
fn duplicate_or_malformed_configuration_is_rejected_without_replacement() {
    let fixture = Fixture::new();
    let path = fixture.config("claude");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    for bytes in [
        r#"{"hooks":{},"hooks":{"Stop":[]}}"#,
        r#"{"hooks":{"Stop":{"hooks":[]}}}"#,
        r#"{"hooks":{"Stop":[{"hooks":"broken"}]}}"#,
        r#"[]"#,
    ] {
        fs::write(&path, bytes).unwrap();
        let output = fixture.run("claude", &["--write"]);
        assert!(!output.status.success(), "{output:?}");
        assert_eq!(fs::read_to_string(&path).unwrap(), bytes);
    }
}

#[test]
fn setup_rejects_symlinked_configuration_without_touching_target() {
    use std::os::unix::fs::symlink;
    let fixture = Fixture::new();
    let target = fixture.home.join("external.json");
    fs::write(&target, "{}").unwrap();
    let path = fixture.config("codex");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    symlink(&target, &path).unwrap();
    let output = fixture.run("codex", &["--write"]);
    assert!(!output.status.success(), "{output:?}");
    assert_eq!(fs::read_to_string(&target).unwrap(), "{}");
    assert!(fs::symlink_metadata(&path)
        .unwrap()
        .file_type()
        .is_symlink());
}

/// Stands in for the installed launcher. It records its arguments and stdin
/// and exits with `FAKE_EXIT`.
const FAKE_LAUNCHER: &str = r#"#!/bin/sh
for arg in "$@"; do printf '%s\n' "$arg"; done > "$FAKE_RECORD/args"
cat > "$FAKE_RECORD/stdin"
exit "${FAKE_EXIT:-0}"
"#;

const OLD_NODE: &str = "/Users/someone/.local/share/mise/installs/node/24.21.0/bin/node";
const OLD_LAUNCHER: &str = "/Users/someone/.local/share/mise/installs/node/24.21.0/lib/node_modules/@xcraftmind/mastermind/bin/mastermind.js";

struct HookRun {
    status: Option<i32>,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    args: Vec<String>,
    stdin: String,
}

impl Fixture {
    fn hook_command(&self, client: &str, event: &str) -> String {
        let preview = self.success(client, &[]);
        preview["hook_config"]["hooks"][event][0]["hooks"][0]["command"]
            .as_str()
            .unwrap()
            .to_owned()
    }

    /// Run a generated command the way a client does: `sh -c` with the hook
    /// event on stdin. `with_launcher` puts a fake `mastermind` on `PATH`.
    fn run_hook(
        &self,
        command: &str,
        cwd: &std::path::Path,
        env: &[(&str, &str)],
        with_launcher: bool,
    ) -> HookRun {
        use std::io::Write;
        use std::process::Stdio;
        let bin = self.home.join("bin");
        let record = self.home.join("record");
        let _ = fs::remove_dir_all(&record);
        fs::create_dir_all(&record).unwrap();
        if with_launcher {
            test_executable::write_executable(bin.join("mastermind"), FAKE_LAUNCHER);
        }
        let path = if with_launcher {
            format!("{}:/usr/bin:/bin", bin.display())
        } else {
            "/usr/bin:/bin".to_owned()
        };
        let mut child = Command::new("/bin/sh")
            .args(["-c", command])
            .current_dir(cwd)
            .env_clear()
            .env("PATH", path)
            .env("FAKE_RECORD", &record)
            .envs(env.iter().copied())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        // A hook that ends without reading stdin closes the pipe first, which
        // is the expected case when the launcher is missing.
        let _ = child
            .stdin
            .take()
            .unwrap()
            .write_all(b"{\"hook_event_name\":\"SessionStart\"}");
        let output = child.wait_with_output().unwrap();
        HookRun {
            status: output.status.code(),
            stdout: output.stdout,
            stderr: output.stderr,
            args: fs::read_to_string(record.join("args"))
                .unwrap_or_default()
                .lines()
                .map(str::to_owned)
                .collect(),
            stdin: fs::read_to_string(record.join("stdin")).unwrap_or_default(),
        }
    }
}

fn receive_args(client: &str, root: &str) -> Vec<String> {
    [
        "miner",
        "hooks",
        "receive",
        "--client",
        client,
        "--project-root",
        root,
    ]
    .map(str::to_owned)
    .to_vec()
}

#[test]
fn generated_commands_name_no_absolute_path() {
    let fixture = Fixture::new();
    let executable = PathBuf::from(env!("CARGO_BIN_EXE_mmcg"));
    for client in ["claude", "codex"] {
        let preview = fixture.success(client, &[]);
        for (event, groups) in preview["hook_config"]["hooks"].as_object().unwrap() {
            let command = groups[0]["hooks"][0]["command"].as_str().unwrap();
            for machine_specific in [
                executable.to_str().unwrap(),
                executable.parent().unwrap().to_str().unwrap(),
                fixture.project.to_str().unwrap(),
                fixture.home.to_str().unwrap(),
                "node",
                "mastermind.js",
                "/Users",
                "/home",
            ] {
                assert!(
                    !command.contains(machine_specific),
                    "{client} {event} names {machine_specific}: {command}"
                );
            }
            // `/dev/null` is the one path that exists on every Unix.
            assert!(!command.replace("/dev/null", "").contains('/'), "{command}");
            assert!(command.contains("exec mastermind miner hooks receive"));
        }
    }
}

#[test]
fn claude_hook_takes_its_project_from_claude_project_dir() {
    let fixture = Fixture::new();
    let command = fixture.hook_command("claude", "SessionStart");
    // Spaces and shell metacharacters stay one argument.
    let project = fixture.home.join("my project's $HOME `x`");
    fs::create_dir(&project).unwrap();
    let elsewhere = fixture.home.join("elsewhere");
    fs::create_dir(&elsewhere).unwrap();

    let run = fixture.run_hook(
        &command,
        &elsewhere,
        &[("CLAUDE_PROJECT_DIR", project.to_str().unwrap())],
        true,
    );
    assert_eq!(run.status, Some(0), "{:?}", run.stderr);
    assert_eq!(run.args, receive_args("claude", project.to_str().unwrap()));
    assert_eq!(run.stdin, "{\"hook_event_name\":\"SessionStart\"}");

    // Without the variable the hook's own directory stands in.
    let run = fixture.run_hook(&command, &elsewhere, &[], true);
    assert_eq!(run.args, receive_args("claude", "."));
}

#[test]
fn codex_hook_ignores_claude_project_dir() {
    let fixture = Fixture::new();
    let command = fixture.hook_command("codex", "SessionStart");
    // Codex sets no project variable, and a Codex started by Claude Code
    // inherits this one for another project.
    let run = fixture.run_hook(
        &command,
        &fixture.project,
        &[("CLAUDE_PROJECT_DIR", "/some/claude/project")],
        true,
    );
    assert_eq!(run.status, Some(0), "{:?}", run.stderr);
    assert_eq!(run.args, receive_args("codex", "."));
}

#[test]
fn a_missing_launcher_ends_every_hook_quietly() {
    let fixture = Fixture::new();
    for client in ["claude", "codex"] {
        let preview = fixture.success(client, &[]);
        for (event, groups) in preview["hook_config"]["hooks"].as_object().unwrap() {
            let command = groups[0]["hooks"][0]["command"].as_str().unwrap();
            let run = fixture.run_hook(command, &fixture.project, &[], false);
            assert_eq!(run.status, Some(0), "{client} {event}");
            assert!(run.stdout.is_empty(), "{client} {event}: {:?}", run.stdout);
            assert!(run.stderr.is_empty(), "{client} {event}: {:?}", run.stderr);
        }
    }
}

#[test]
fn a_launcher_that_fails_is_not_hidden() {
    let fixture = Fixture::new();
    let command = fixture.hook_command("claude", "Stop");
    let run = fixture.run_hook(&command, &fixture.project, &[("FAKE_EXIT", "3")], true);
    assert_eq!(run.status, Some(3));
}

#[test]
fn setup_reports_when_the_launcher_is_not_on_path() {
    let fixture = Fixture::new();
    let preview = fixture.success("claude", &[]);
    assert_eq!(preview["launcher_on_path"], false);
    let limits = preview["limits"].to_string();
    assert!(
        limits.contains("`mastermind` is not on this shell's PATH"),
        "{limits}"
    );

    let bin = fixture.home.join("bin");
    test_executable::write_executable(bin.join("mastermind"), FAKE_LAUNCHER);
    let output = Command::new(env!("CARGO_BIN_EXE_mmcg"))
        .current_dir(&fixture.project)
        .env_clear()
        .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
        .env("HOME", &fixture.home)
        .args(["miner", "hooks", "setup", "--client", "claude"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let found: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(found["launcher_on_path"], true);
    assert!(!found["limits"]
        .to_string()
        .contains("not on this shell's PATH"));
}

/// What an earlier release wrote: absolute node and launcher paths and the
/// first marker.
fn legacy_command(client: &str, project: &std::path::Path) -> String {
    format!(
        "'{OLD_NODE}' '{OLD_LAUNCHER}' miner hooks receive --client '{client}' --project-root '{}' # mastermind-persona-hook-v1:{client}:{}",
        project.display(),
        mmcg::hex::sha256(project.to_str().unwrap().as_bytes())
    )
}

#[test]
fn setup_rewrites_hooks_with_absolute_paths_and_keeps_everything_else() {
    let fixture = Fixture::new();
    for client in ["claude", "codex"] {
        let path = fixture.config(client);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let preview = fixture.success(client, &[]);
        let mut old = json!({
            "permissions": {"allow": ["Bash(ls)"]},
            "hooks": {
                "PreToolUse": [{"matcher":"Bash", "hooks":[
                    {"type":"command", "command":"printf unrelated", "timeout":9}
                ]}],
                "CustomEvent": [{"hooks":[{"type":"command", "command":"custom"}]}]
            }
        });
        // An unrelated hook that carries the old marker of another project
        // belongs to that project and stays.
        let other = fixture.home.join("other-project");
        let foreign = legacy_command(client, &other);
        old["hooks"]["Stop"] = json!([{"hooks":[{"type":"command","command":foreign}]}]);
        for event in preview["events"].as_array().unwrap() {
            let event = event.as_str().unwrap();
            let handler = json!({"type":"command","timeout":3,"statusMessage":"old",
                "command": legacy_command(client, &fixture.project)});
            old["hooks"]
                .as_object_mut()
                .unwrap()
                .entry(event)
                .or_insert_with(|| json!([]))
                .as_array_mut()
                .unwrap()
                .push(json!({"hooks":[handler]}));
        }
        fs::write(&path, serde_json::to_vec_pretty(&old).unwrap()).unwrap();

        // A preview shows the change and writes nothing.
        let dry = fixture.success(client, &[]);
        assert_eq!(dry["changed"], true);
        assert_eq!(dry["written"], false);

        assert_eq!(fixture.success(client, &["--write"])["written"], true);
        let text = fs::read_to_string(&path).unwrap();
        let ours = format!(
            "persona-hook-v1:{client}:{}",
            mmcg::hex::sha256(fixture.project.to_str().unwrap().as_bytes())
        );
        assert!(!text.contains(&ours), "{text}");
        assert_eq!(
            text.matches(OLD_NODE).count(),
            1,
            "only the other project's"
        );
        let new: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(new["permissions"], old["permissions"]);
        assert_eq!(new["hooks"]["CustomEvent"], old["hooks"]["CustomEvent"]);
        assert_eq!(new["hooks"]["PreToolUse"][0], old["hooks"]["PreToolUse"][0]);
        // The other project's registration stays untouched, ahead of ours.
        assert_eq!(new["hooks"]["Stop"][0], old["hooks"]["Stop"][0]);
        let mut owned = 0;
        for (event, groups) in new["hooks"].as_object().unwrap() {
            for group in groups.as_array().unwrap() {
                for handler in group["hooks"].as_array().unwrap() {
                    let command = handler["command"].as_str().unwrap();
                    if command.contains("persona-hook-v2") {
                        owned += 1;
                        assert_eq!(
                            handler, &preview["hook_config"]["hooks"][event][0]["hooks"][0],
                            "{event}"
                        );
                    }
                }
            }
        }
        assert_eq!(owned, preview["events"].as_array().unwrap().len());

        // Running it again changes nothing.
        let first = fs::read(&path).unwrap();
        assert_eq!(fixture.success(client, &["--write"])["written"], false);
        assert_eq!(fs::read(&path).unwrap(), first);
    }
}

#[test]
fn removal_deletes_hooks_with_absolute_paths_too() {
    let fixture = Fixture::new();
    let path = fixture.config("claude");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let old = json!({"hooks": {"Stop": [
        {"hooks":[{"type":"command","command":"printf unrelated"}]},
        {"hooks":[{"type":"command","command":legacy_command("claude", &fixture.project)}]},
    ]}});
    fs::write(&path, serde_json::to_vec_pretty(&old).unwrap()).unwrap();
    fixture.success("claude", &["--remove", "--write"]);
    let after: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(
        after,
        json!({"hooks": {"Stop": [{"hooks":[{"type":"command","command":"printf unrelated"}]}]}})
    );
}

#[test]
fn a_hook_run_in_a_subdirectory_records_for_the_project() {
    let fixture = Fixture::new();
    let bin = fixture.home.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_mmcg"), bin.join("mastermind")).unwrap();
    for client in ["claude", "codex"] {
        fixture.success(client, &["--write"]);
    }
    // The capture boundary follows the repository, so a session in a
    // subdirectory belongs to the project once it is a git checkout.
    let init = Command::new("git")
        .args(["init", "-q"])
        .current_dir(&fixture.project)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", &fixture.home)
        .output()
        .unwrap();
    assert!(init.status.success(), "{init:?}");
    let nested = fixture.project.join("src/deeper");
    fs::create_dir_all(&nested).unwrap();
    let hook = |client: &str, cwd: &std::path::Path| {
        let command = fixture.hook_command(client, "SessionStart");
        let event = json!({"session_id":"s1","hook_event_name":"SessionStart","cwd":cwd});
        let mut child = Command::new("/bin/sh")
            .args(["-c", &command])
            .current_dir(cwd)
            .env_clear()
            .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
            .env("HOME", &fixture.home)
            .env("CODEX_HOME", fixture.home.join("custom-codex"))
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        // A hook that ends without reading its input closes the pipe first.
        let _ = std::io::Write::write_all(
            &mut child.stdin.take().unwrap(),
            event.to_string().as_bytes(),
        );
        child.wait_with_output().unwrap()
    };
    let observed = |client: &str| -> u64 {
        let output = Command::new(env!("CARGO_BIN_EXE_mmcg"))
            .current_dir(&fixture.project)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", &fixture.home)
            .env("CODEX_HOME", fixture.home.join("custom-codex"))
            .args([
                "miner",
                "hooks",
                "status",
                "--client",
                client,
                "--project-root",
            ])
            .arg(&fixture.project)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        let status: Value = serde_json::from_slice(&output.stdout).unwrap();
        status["readiness"]["activation"]["session_start_observations"]
            .as_u64()
            .unwrap()
    };
    for client in ["claude", "codex"] {
        assert_eq!(observed(client), 0);
        let output = hook(client, &nested);
        assert!(output.status.success(), "{client}: {output:?}");
        assert_eq!(observed(client), 1, "{client} recorded nothing");
    }
}

#[test]
fn no_op_removal_preserves_existing_empty_settings_and_event_arrays() {
    let fixture = Fixture::new();
    let path = fixture.config("codex");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    for bytes in [r#"{"hooks":{}}"#, r#"{"hooks":{"Stop":[]}}"#] {
        fs::write(&path, bytes).unwrap();
        assert_eq!(
            fixture.success("codex", &["--remove", "--write"])["written"],
            false
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), bytes);
    }
}

#[test]
fn replacement_preserves_file_permissions_and_configuration_size_is_bounded() {
    use std::os::unix::fs::PermissionsExt;
    let fixture = Fixture::new();
    let path = fixture.config("claude");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, "{}").unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
    fixture.success("claude", &["--write"]);
    assert_eq!(
        fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o640
    );
    let oversized = vec![b' '; 1024 * 1024 + 1];
    fs::write(&path, &oversized).unwrap();
    let output = fixture.run("claude", &["--write"]);
    assert!(!output.status.success(), "{output:?}");
    assert_eq!(fs::read(&path).unwrap(), oversized);
}
