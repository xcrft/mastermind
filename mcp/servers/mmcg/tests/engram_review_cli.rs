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
    fs::write(&path, verdict(&committed, "accept")).unwrap();
    let before = lessons_file(&root);
    assert_eq!(
        failures(&auto(&root)),
        serde_json::json!(["no_local_provenance"])
    );
    assert_eq!(lessons_file(&root), before);

    // Record it the way the lessons writer does. The record is named after
    // the repository and the entry's id, kind, task and creation date.
    let canonical = fs::canonicalize(&root).unwrap();
    let repo = sha256(&format!(
        "mastermind/engram-repo/v1\0{}",
        canonical.to_str().unwrap()
    ));
    let record = sha256(&format!(
        "mastermind/engram-candidate/v1\0{repo}\0{ID}\0gotcha\0\0"
    ));
    let candidates = home.join(".mastermind/engram-candidates");
    fs::create_dir_all(&candidates).unwrap();
    fs::write(candidates.join(record), "").unwrap();

    let fresh = packet(&root);
    assert_eq!(fresh["gate_failures"], serde_json::json!([]));
    assert_eq!(fresh["repo"], serde_json::json!(repo));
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
