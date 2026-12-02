//! The impact skills say how to read `mastermind status`. These tests keep
//! their words in line with the text and JSON the command prints.

use std::path::{Path, PathBuf};
use std::process::Command;

/// The `project.index` fields the skills read, with the value of a current
/// index. `None` stands for null.
const CURRENT: [(&str, Option<&str>); 9] = [
    ("db_exists", Some("true")),
    ("stale_count", Some("0")),
    ("extractor_contract_current", Some("true")),
    ("concept_contract_current", Some("true")),
    ("history_freshness", Some("\"fresh\"")),
    ("database_error", None),
    ("root_error", None),
    ("freshness_error", None),
    ("history_freshness_error", None),
];

const SKILLS: [&str; 2] = [
    "skills/workflow/mastermind-change-impact/SKILL.md",
    "skills/workflow/mastermind-test-impact/SKILL.md",
];

fn repository_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../..")
}

fn mastermind(args: &[&str], root: &Path) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_mmcg"))
        .args(args)
        .arg(root)
        .output()
        .unwrap()
}

fn git(root: &Path, args: &[&str]) {
    let status = Command::new("git")
        .current_dir(root)
        .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
        .args(["-c", "commit.gpgsign=false"])
        .args(args)
        .status()
        .unwrap();
    assert!(status.success(), "git {args:?}");
}

fn indexed_repository() -> tempfile::TempDir {
    let source = tempfile::tempdir().unwrap();
    std::fs::write(source.path().join("lib.rs"), "pub fn current() {}\n").unwrap();
    git(source.path(), &["init", "-q"]);
    git(source.path(), &["add", "."]);
    git(source.path(), &["commit", "-q", "-m", "start"]);
    assert!(mastermind(&["index"], source.path()).status.success());
    source
}

#[test]
fn status_names_an_outdated_extractor_contract() {
    let source = indexed_repository();
    let index = rusqlite::Connection::open(source.path().join(".mastermind/mmcg.db")).unwrap();
    index
        .execute(
            "UPDATE meta SET value = 'mmcg-extractors-v11' WHERE key = 'extractor_contract_version'",
            [],
        )
        .unwrap();
    drop(index);

    let text = mastermind(&["status"], source.path());
    let text = String::from_utf8_lossy(&text.stdout);
    assert!(
        text.contains("Index stale_or_incomplete: 1 files"),
        "{text}"
    );
    assert!(
        text.contains("The extractor contract is outdated"),
        "{text}"
    );

    let json = mastermind(&["status", "--json"], source.path());
    let status: serde_json::Value = serde_json::from_slice(&json.stdout).unwrap();
    assert_eq!(
        status["project"]["index"]["extractor_contract_current"],
        false
    );
}

#[test]
fn the_impact_skills_name_the_status_fields_of_a_current_index() {
    let source = indexed_repository();

    let text = mastermind(&["status"], source.path());
    assert!(
        String::from_utf8_lossy(&text.stdout).contains("Index current"),
        "{}",
        String::from_utf8_lossy(&text.stdout)
    );
    let json = mastermind(&["status", "--json"], source.path());
    let status: serde_json::Value = serde_json::from_slice(&json.stdout).unwrap();
    let index = &status["project"]["index"];
    for (field, value) in CURRENT {
        let observed = index
            .get(field)
            .unwrap_or_else(|| panic!("status --json has no project.index.{field}"));
        match value {
            Some(value) => assert_eq!(observed.to_string(), value, "{field}"),
            None => assert!(observed.is_null(), "{field}: {observed}"),
        }
    }

    for skill in SKILLS {
        let words = std::fs::read_to_string(repository_root().join(skill))
            .unwrap()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        assert!(words.contains("`Index current`"), "{skill}");
        assert!(words.contains("`--json`, `project.index`"), "{skill}");
        for (field, _) in CURRENT {
            assert!(
                words.contains(&format!("`{field}`")),
                "{skill} names {field}"
            );
        }
    }
}

#[test]
fn status_names_concept_drift_without_an_extractor_warning() {
    let source = indexed_repository();
    let index = rusqlite::Connection::open(source.path().join(".mastermind/mmcg.db")).unwrap();
    index
        .execute(
            "UPDATE meta SET value = 'outdated' WHERE key = 'concept_normalization_version'",
            [],
        )
        .unwrap();
    drop(index);

    let text = mastermind(&["status"], source.path());
    assert!(text.status.success());
    let text = String::from_utf8_lossy(&text.stdout);
    assert!(text.contains("Index stale_or_incomplete"), "{text}");
    assert!(text.contains("The concept contract is outdated"), "{text}");
    assert!(
        !text.contains("The extractor contract is outdated"),
        "{text}"
    );
    assert!(!text.contains("Project history is"), "{text}");

    let json = mastermind(&["status", "--json"], source.path());
    assert!(json.status.success());
    let status: serde_json::Value = serde_json::from_slice(&json.stdout).unwrap();
    let index = &status["project"]["index"];
    assert_eq!(index["extractor_contract_current"], true);
    assert_eq!(index["concept_contract_current"], false);
    assert_eq!(index["history_freshness"], "fresh");
    assert_eq!(index["stale_count"], 0);
}

#[test]
fn status_names_oversized_history_without_an_extractor_warning() {
    let source = indexed_repository();
    std::fs::write(
        source.path().join("CONTEXT.md"),
        vec![b'x'; 1024 * 1024 + 1],
    )
    .unwrap();

    for (rebuild, expected) in [(false, "stale"), (true, "incomplete")] {
        if rebuild {
            assert!(mastermind(&["index"], source.path()).status.success());
        }
        let text = mastermind(&["status"], source.path());
        assert!(text.status.success());
        let text = String::from_utf8_lossy(&text.stdout);
        assert!(text.contains("Index stale_or_incomplete"), "{text}");
        assert!(
            text.contains(&format!("Project history is {expected}.")),
            "{text}"
        );
        assert!(
            !text.contains("The extractor contract is outdated"),
            "{text}"
        );
        assert!(!text.contains("The concept contract is outdated"), "{text}");

        let json = mastermind(&["status", "--json"], source.path());
        assert!(json.status.success());
        let status: serde_json::Value = serde_json::from_slice(&json.stdout).unwrap();
        let index = &status["project"]["index"];
        assert_eq!(index["extractor_contract_current"], true);
        assert_eq!(index["concept_contract_current"], true);
        assert_eq!(index["history_freshness"], expected);
        assert_eq!(index["stale_count"], 0);
    }
}
