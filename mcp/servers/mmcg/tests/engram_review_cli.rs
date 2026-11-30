//! `mmcg engram` review through the public CLI. Accepting a lesson makes its
//! text reach agents, so a run with no terminal must not do it by default.

use std::fs;
use std::path::Path;
use std::process::{Command, Output, Stdio};

const LESSONS: &str = ".mastermind/tasks/_lessons.md";
const ID: &str = "lesson-aaaaaaaaaaaaaaaa";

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
fn accept_and_confirm_need_a_terminal_or_an_explicit_flag() {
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

    let accepted = mmcg(
        &root,
        &home,
        &[
            "engram",
            "accept",
            ID,
            "--by",
            "Tester",
            "--assume-reviewed",
        ],
    );
    assert!(
        accepted.status.success(),
        "{}",
        String::from_utf8_lossy(&accepted.stderr)
    );
    let outcome: serde_json::Value = serde_json::from_slice(&accepted.stdout).unwrap();
    assert_eq!(outcome["status"], "active");
    assert_eq!(outcome["served"], true);
    let after = lessons_file(&root);
    assert!(after.contains("- **Status:** active\n"));
    assert!(after.contains("- **Accepted by:** `Tester`\n"));
    assert!(!after.contains("Accepted hash"));
    // The acceptance is a file in the reviewer's home, outside the repository.
    let accepted: Vec<_> = fs::read_dir(home.join(".mastermind/engram-accepted"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    assert_eq!(accepted.len(), 1);
    assert_eq!(accepted[0].len(), 64);
    assert!(!root.join(".mastermind/engram-accepted").exists());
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
        &[
            "engram",
            "accept",
            ID,
            "--auto",
            "--verdict",
            "v.json",
            "--assume-reviewed",
        ][..],
    ] {
        assert!(!mmcg(&root, &home, args).status.success(), "{args:?}");
    }

    let packet = mmcg(&root, &home, &["engram", "review-packet", ID]);
    assert!(
        packet.status.success(),
        "{}",
        String::from_utf8_lossy(&packet.stderr)
    );
    let packet: serde_json::Value = serde_json::from_slice(&packet.stdout).unwrap();
    assert_eq!(packet["gate_failures"], serde_json::json!([]));
    let verdict = |answer: &str| {
        serde_json::json!({
            "schema": packet["schema"],
            "gate": packet["gate"],
            "id": packet["id"],
            "review_hash": packet["review_hash"],
            "verdict": answer,
            "reason": "The formatter rule matches the lint step in the file.",
        })
        .to_string()
    };
    let path = temp.path().join("verdict.json");
    let path_arg = path.to_str().unwrap();

    fs::write(&path, verdict("reject")).unwrap();
    let before = lessons_file(&root);
    let refused = mmcg(
        &root,
        &home,
        &["engram", "accept", ID, "--auto", "--verdict", path_arg],
    );
    assert_eq!(refused.status.code(), Some(1));
    let outcome: serde_json::Value = serde_json::from_slice(&refused.stdout).unwrap();
    assert_eq!(outcome["accepted"], false);
    assert_eq!(
        outcome["gate_failures"],
        serde_json::json!(["reviewer_rejected"])
    );
    assert_eq!(lessons_file(&root), before);

    fs::write(&path, verdict("accept")).unwrap();
    let accepted = mmcg(
        &root,
        &home,
        &["engram", "accept", ID, "--auto", "--verdict", path_arg],
    );
    assert!(
        accepted.status.success(),
        "{}",
        String::from_utf8_lossy(&accepted.stderr)
    );
    let outcome: serde_json::Value = serde_json::from_slice(&accepted.stdout).unwrap();
    assert_eq!(outcome["accepted"], true);
    assert_eq!(outcome["served"], true);
    assert!(lessons_file(&root).contains("- **Accepted by:** `auto-review engram-auto-v1`\n"));
    assert_eq!(
        fs::read_dir(home.join(".mastermind/engram-accepted"))
            .unwrap()
            .count(),
        1
    );
}
