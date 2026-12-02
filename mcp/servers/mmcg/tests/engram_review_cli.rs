//! `mmcg engram` review through the public CLI. Accepting a lesson makes its
//! text reach agents, so a run with no terminal must not do it by default.

use std::fs;
use std::path::Path;
use std::process::{Command, Output, Stdio};

const LESSONS: &str = ".mastermind/tasks/_lessons.md";
const ID: &str = "lesson-aaaaaaaaaaaaaaaa";

fn sha256(text: &str) -> String {
    use sha2::Digest;
    sha2::Sha256::digest(text.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn lessons_file(root: &Path) -> String {
    fs::read_to_string(root.join(LESSONS)).unwrap()
}

fn mmcg(root: &Path, home: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_mmcg"))
        .args(args)
        .arg("--root")
        .arg(root)
        .current_dir(root)
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", home.join("gitconfig"))
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

fn fixture() -> (tempfile::TempDir, std::path::PathBuf, std::path::PathBuf) {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("project");
    let home = temp.path().join("home");
    fs::create_dir_all(root.join(".mastermind/tasks")).unwrap();
    fs::create_dir_all(&home).unwrap();
    let init = Command::new("git")
        .args(["init", "-q"])
        .current_dir(&root)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", home.join("gitconfig"))
        .status()
        .unwrap();
    assert!(init.success());
    fs::write(
        root.join(LESSONS),
        format!(
            "# Project lessons\n\n## {ID}\n\n- **Status:** candidate\n- **Kind:** `gotcha`\n- **Triggers:** `check:lint`\n- **Reusable lesson:** Run the formatter before lint.\n"
        ),
    )
    .unwrap();
    (temp, root, home)
}

#[test]
fn accept_and_confirm_need_a_terminal() {
    let (_temp, root, home) = fixture();
    let before = lessons_file(&root);
    for args in [
        &["engram", "accept", ID, "--by", "Tester"][..],
        &["engram", "confirm", ID][..],
    ] {
        let refused = mmcg(&root, &home, args);
        assert!(!refused.status.success(), "{args:?}");
        let stderr = String::from_utf8_lossy(&refused.stderr);
        assert!(
            stderr.contains("engram_review_needs_terminal"),
            "{args:?}: {stderr}"
        );
        assert_eq!(lessons_file(&root), before, "a refusal writes nothing");
    }

    // There is no flag that skips the question. Unattended acceptance is
    // `accept --auto` behind the gate.
    for args in [
        &[
            "engram",
            "accept",
            ID,
            "--by",
            "Tester",
            "--assume-reviewed",
        ][..],
        &["engram", "confirm", ID, "--assume-reviewed"][..],
    ] {
        let refused = mmcg(&root, &home, args);
        assert_eq!(refused.status.code(), Some(2), "{args:?}");
        assert!(
            String::from_utf8_lossy(&refused.stderr).contains("--assume-reviewed"),
            "{args:?}"
        );
    }
    assert_eq!(lessons_file(&root), before);
    assert!(!home.join(".mastermind/engram-accepted").exists());
}

#[test]
fn engram_anchor_writes_the_anchor_without_printing_its_hash() {
    let (_temp, root, home) = fixture();
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(root.join("src/lint.rs"), "fn lint() {}\n").unwrap();
    fs::write(root.join(".env"), "TOKEN=abc\n").unwrap();

    let added = mmcg(&root, &home, &["engram", "anchor", ID, "src/lint.rs#L1"]);
    assert!(
        added.status.success(),
        "{}",
        String::from_utf8_lossy(&added.stderr)
    );
    let stdout = String::from_utf8_lossy(&added.stdout);
    let outcome: serde_json::Value = serde_json::from_slice(&added.stdout).unwrap();
    assert_eq!(outcome["target"], "src/lint.rs#L1");
    assert!(!stdout.contains('@'), "{stdout}");
    let anchors = lessons_file(&root);
    let line = anchors
        .lines()
        .find(|line| line.starts_with("- **Anchors:**"))
        .unwrap();
    let hash = line.rsplit('@').next().unwrap().trim_end_matches('`');
    assert!(!stdout.contains(hash), "{stdout}");

    let before = lessons_file(&root);
    for target in [".env#L1", ".git/config#L1"] {
        let refused = mmcg(&root, &home, &["engram", "anchor", ID, target]);
        assert!(!refused.status.success(), "{target}");
        assert!(
            String::from_utf8_lossy(&refused.stderr).contains("engram_anchor_path_refused"),
            "{target}"
        );
    }
    assert_eq!(lessons_file(&root), before);

    let gone = mmcg(&root, &home, &["query", "engram-anchor", "src/lint.rs#L1"]);
    assert!(!gone.status.success(), "the old hash query is gone");
}

#[test]
fn reject_needs_no_terminal_because_it_serves_nothing() {
    let (_temp, root, home) = fixture();
    let rejected = mmcg(&root, &home, &["engram", "reject", ID]);
    assert!(
        rejected.status.success(),
        "{}",
        String::from_utf8_lossy(&rejected.stderr)
    );
    assert!(lessons_file(&root).contains("- **Status:** resolved\n"));
}

#[test]
fn auto_accept_needs_no_terminal_but_a_verdict_for_this_lesson() {
    let (temp, root, home) = fixture();
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(root.join("src/lint.rs"), "fn lint() {}\n").unwrap();
    let added = mmcg(&root, &home, &["engram", "anchor", ID, "src/lint.rs#L1"]);
    assert!(
        added.status.success(),
        "{}",
        String::from_utf8_lossy(&added.stderr)
    );

    for args in [
        &["engram", "accept", ID, "--auto"][..],
        &[
            "engram",
            "accept",
            ID,
            "--auto",
            "--verdict",
            "v.json",
            "--by",
            "X",
        ][..],
    ] {
        assert!(!mmcg(&root, &home, args).status.success(), "{args:?}");
    }

    let packet = |root: &Path| -> serde_json::Value {
        let packet = mmcg(root, &home, &["engram", "review-packet", ID]);
        assert!(
            packet.status.success(),
            "{}",
            String::from_utf8_lossy(&packet.stderr)
        );
        serde_json::from_slice(&packet.stdout).unwrap()
    };
    let verdict = |packet: &serde_json::Value, answer: &str| {
        let mut verdict = packet.clone();
        let object = verdict.as_object_mut().unwrap();
        for field in ["fenced", "anchors", "gate_failures"] {
            object.remove(field);
        }
        object.insert("verdict".into(), answer.into());
        object.insert(
            "reason".into(),
            "The formatter rule matches the lint step in the file.".into(),
        );
        verdict.to_string()
    };
    let path = temp.path().join("verdict.json");
    let path_arg = path.to_str().unwrap();
    let auto = |root: &Path| {
        mmcg(
            root,
            &home,
            &["engram", "accept", ID, "--auto", "--verdict", path_arg],
        )
    };
    let failures = |output: &Output| {
        assert_eq!(output.status.code(), Some(1));
        let outcome: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(outcome["accepted"], false);
        outcome["gate_failures"].clone()
    };

    // The fixture's candidate was written by the test, not by the
    // controller on this machine.
    let committed = packet(&root);
    assert_eq!(
        committed["gate_failures"],
        serde_json::json!(["no_local_provenance"])
    );
    for field in ["nonce", "expires", "token"] {
        assert!(committed[field].is_null(), "{field}");
    }
    fs::write(&path, verdict(&committed, "accept")).unwrap();
    let before = lessons_file(&root);
    assert_eq!(
        failures(&auto(&root)),
        serde_json::json!(["no_local_provenance", "verdict_malformed"])
    );
    assert_eq!(lessons_file(&root), before);

    // Record the current text the way the controller's writers do: an
    // empty file named after the repository id and the review hash.
    let repo = committed["repo"].as_str().unwrap().to_owned();
    assert_eq!(repo.len(), 64);
    let record = |review_hash: &str| {
        sha256(&format!(
            "mastermind/engram-candidate/v2\0{repo}\0{review_hash}"
        ))
    };
    let candidates = home.join(".mastermind/engram-candidates");
    fs::create_dir_all(&candidates).unwrap();
    fs::write(
        candidates.join(record(committed["review_hash"].as_str().unwrap())),
        "",
    )
    .unwrap();
    // `engram lesson` rewrites the text and carries the record to it.
    let written = mmcg(
        &root,
        &home,
        &[
            "engram",
            "lesson",
            ID,
            "Run the formatter before the lint step.",
        ],
    );
    assert!(
        written.status.success(),
        "{}",
        String::from_utf8_lossy(&written.stderr)
    );
    assert!(lessons_file(&root)
        .contains("- **Reusable lesson:** Run the formatter before the lint step.\n"));
    let before = lessons_file(&root);

    let fresh = packet(&root);
    assert_eq!(fresh["gate_failures"], serde_json::json!([]));
    assert_eq!(fresh["repo"], serde_json::json!(repo));
    assert!(candidates
        .join(record(fresh["review_hash"].as_str().unwrap()))
        .is_file());
    // A verdict written by hand, with no token, is refused.
    let mut forged: serde_json::Value = serde_json::from_str(&verdict(&fresh, "accept")).unwrap();
    forged["token"] = "0".repeat(64).into();
    fs::write(&path, forged.to_string()).unwrap();
    assert_eq!(
        failures(&auto(&root)),
        serde_json::json!(["verdict_unauthenticated"])
    );

    fs::write(&path, verdict(&packet(&root), "reject")).unwrap();
    assert_eq!(
        failures(&auto(&root)),
        serde_json::json!(["reviewer_rejected"])
    );
    assert_eq!(lessons_file(&root), before);

    fs::write(&path, verdict(&packet(&root), "accept")).unwrap();
    let accepted = auto(&root);
    assert!(
        accepted.status.success(),
        "{}",
        String::from_utf8_lossy(&accepted.stderr)
    );
    let outcome: serde_json::Value = serde_json::from_slice(&accepted.stdout).unwrap();
    assert_eq!(outcome["accepted"], true);
    assert_eq!(outcome["served"], true);
    assert!(lessons_file(&root).contains("- **Accepted by:** `auto-review engram-auto-v2`\n"));
    assert_eq!(
        fs::read_dir(home.join(".mastermind/engram-accepted"))
            .unwrap()
            .count(),
        1
    );
    // The same verdict again finds its nonce used.
    assert!(!auto(&root).status.success());
}

#[test]
fn invalid_lesson_errors_name_the_field_count_and_recovery() {
    let (_temp, root, home) = fixture();
    let body = lessons_file(&root).replace("Run the formatter before lint.", &"x".repeat(1440));
    fs::write(root.join(LESSONS), &body).unwrap();
    let output = mmcg(&root, &home, &["engram", "reject", ID]);
    assert!(!output.status.success());
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(
        error.contains("Reusable lesson: 1440 characters"),
        "{error}"
    );
    assert!(error.contains("1000-character limit"), "{error}");
    assert!(error.contains("Shorten this field"), "{error}");
    assert!(!error.contains("xxxx"));
    assert_eq!(lessons_file(&root), body);
    assert!(!home.join(".mastermind/engram-accepted").exists());
}

#[test]
fn legacy_active_inventory_does_not_use_review_credentials() {
    let (_temp, root, home) = fixture();
    let mut body = String::from("# Project lessons\n");
    for index in 0..72 {
        body.push_str(&format!("\n## lesson-{index}\n- **Status:** active\n- **Kind:** gotcha\n- **Reusable lesson:** Review this legacy lesson by hand.\n"));
    }
    fs::write(root.join(LESSONS), &body).unwrap();
    for index in 0..72 {
        let id = format!("lesson-{index}");
        let output = mmcg(&root, &home, &["engram", "review-packet", &id]);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let packet: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert!(packet["gate_failures"]
            .as_array()
            .unwrap()
            .iter()
            .any(|failure| failure == "not_a_candidate"));
        for field in ["nonce", "expires", "token"] {
            assert!(packet[field].is_null(), "{id} {field}");
        }
    }
    assert_eq!(lessons_file(&root), body);
    for path in [
        "engram-review-nonces",
        "engram-review.key",
        "engram-accepted",
    ] {
        assert!(!home.join(".mastermind").join(path).exists(), "{path}");
    }
}

#[cfg(unix)]
#[test]
fn terminal_approval_refuses_the_entry_replaced_after_the_prompt() {
    let (_temp, root, home) = fixture();
    let script = r#"
import json, os, pathlib, pty, select, subprocess, sys, time
binary, root, ident = sys.argv[1:]
path = pathlib.Path(root) / '.mastermind/tasks/_lessons.md'
def answer(action, replace):
    master, slave = pty.openpty()
    child = None
    try:
        args = [binary, 'engram', action, ident, '--root', root]
        if action == 'accept':
            args += ['--by', 'Tester']
        child = subprocess.Popen(args,
            stdin=slave, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        os.close(slave)
        slave = None
        output = b''
        deadline = time.monotonic() + 10
        while b'[y/N]' not in output:
            remaining = deadline - time.monotonic()
            assert remaining > 0, 'prompt timed out'
            ready, _, _ = select.select([child.stderr], [], [], remaining)
            assert ready, 'prompt timed out'
            chunk = os.read(child.stderr.fileno(), 4096)
            assert chunk, output.decode()
            output += chunk
        if replace:
            path.write_text(path.read_text().replace('Run the formatter before lint.', 'The entry changed after display.'))
        os.write(master, b'y\n')
        stdout, stderr = child.communicate(timeout=10)
        return {'code': child.returncode, 'stderr': (output + stderr).decode(), 'stdout': stdout.decode()}
    finally:
        if child is not None:
            if child.poll() is None:
                child.kill()
            child.wait()
            child.stdout.close()
            child.stderr.close()
        os.close(master)
        if slave is not None:
            os.close(slave)
original = path.read_text()
results = [answer('accept', True)]
assert not (pathlib.Path(os.environ['HOME']) / '.mastermind/engram-accepted').exists()
path.write_text(original)
accepted = answer('accept', False)
assert accepted['code'] == 0, accepted
store = pathlib.Path(os.environ['HOME']) / '.mastermind/engram-accepted'
before = sorted(p.name for p in store.iterdir())
results.append(answer('confirm', True))
assert sorted(p.name for p in store.iterdir()) == before
assert 'The entry changed after display.' in path.read_text()
print(json.dumps(results))
"#;
    let output = Command::new("python3")
        .args(["-c", script, env!("CARGO_BIN_EXE_mmcg")])
        .arg(&root)
        .arg(ID)
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", home.join("gitconfig"))
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let results: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    for result in results.as_array().unwrap() {
        assert_eq!(result["code"], 1, "{result}");
        assert!(
            result["stderr"]
                .as_str()
                .unwrap()
                .contains("engram_review_changed"),
            "{result}"
        );
    }
}
