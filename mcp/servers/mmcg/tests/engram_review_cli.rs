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
    assert!(after.contains("- **Accepted hash:** "));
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
