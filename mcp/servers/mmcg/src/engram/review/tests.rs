use super::*;
use std::fs;

const TODAY: &str = "2026-11-28";
const LESSONS: &str = ".mastermind/tasks/_lessons.md";

fn entry(id: &str, status: &str, extra: &str, lesson: &str) -> String {
    format!(
        "\n## {id}\n\n- **Created:** 2026-11-20\n- **Last seen:** 2026-11-27\n- **Occurrences:** 1\n- **Status:** {status}\n- **Task:** `042-limits`\n- **Kind:** `sync_rule`\n{extra}- **Provenance:** mastermind controller\n- **Evidence:** `.mastermind/tasks/042-limits/audit.json`\n- **Supersedes:** none\n- **Reusable lesson:** {lesson}\n"
    )
}

fn repository(lessons: &str, files: &[(&str, &str)]) -> tempfile::TempDir {
    let root = tempfile::tempdir().unwrap();
    for (path, body) in files.iter().chain([&(LESSONS, lessons)]) {
        let path = root.path().join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, body).unwrap();
    }
    root
}

fn lessons(root: &tempfile::TempDir) -> String {
    fs::read_to_string(root.path().join(LESSONS)).unwrap()
}

fn only(root: &tempfile::TempDir, id: &str) -> Entry {
    parse(&lessons(root), Scope::Project)
        .entries
        .into_iter()
        .find(|entry| entry.id == id)
        .unwrap()
}

#[test]
fn accept_needs_a_written_lesson_and_keeps_every_other_byte() {
    let other = entry(
        "lesson-bbbbbbbbbbbbbbbb",
        "active",
        "",
        "Keep both files in step.",
    );
    let pending = entry(
        "lesson-aaaaaaaaaaaaaaaa",
        "candidate",
        "",
        "pending semantic review",
    );
    let crlf = |text: &str| text.replace('\n', "\r\n");
    let root = repository(&crlf(&format!("# Project lessons\n{pending}{other}")), &[]);
    let before = lessons(&root);

    let refused = review(
        root.path(),
        None,
        "lesson-aaaaaaaaaaaaaaaa",
        Action::Accept,
        TODAY,
    );
    assert!(refused.unwrap_err().contains("engram_lesson_pending"));
    assert_eq!(lessons(&root), before, "a refusal writes nothing");

    let written = before.replace(
        "pending semantic review",
        "Bump the API version in both files together.",
    );
    fs::write(root.path().join(LESSONS), &written).unwrap();
    let outcome = review(
        root.path(),
        None,
        "lesson-aaaaaaaaaaaaaaaa",
        Action::Accept,
        TODAY,
    )
    .unwrap();
    assert_eq!(outcome.status, "active");
    assert_eq!(outcome.last_verified.as_deref(), Some(TODAY));

    let after = lessons(&root);
    assert_eq!(
        after,
        written
            .replace("- **Status:** candidate\r\n", "- **Status:** active\r\n",)
            .replace(
                "- **Reusable lesson:** Bump",
                "- **Last verified:** 2026-11-28\r\n- **Reusable lesson:** Bump",
            ),
        "only the reviewed fields change, with the file's own line endings"
    );
    assert!(after.ends_with(&crlf(&other)));

    let again = review(
        root.path(),
        None,
        "lesson-aaaaaaaaaaaaaaaa",
        Action::Accept,
        TODAY,
    );
    assert!(again.unwrap_err().contains("engram_not_a_candidate"));
}

#[test]
fn confirm_strengthens_a_current_lesson_and_refuses_one_whose_code_changed() {
    let code = "fn limit() -> u32 {\n    10\n}\n";
    let hash = super::super::hash_lines(&["fn limit() -> u32 {", "    10", "}"]);
    let anchors = format!("- **Anchors:** `src/limits.rs#L1-L3@{hash}`, `docs/*.md`\n");
    let body = format!(
        "# Project lessons\n{}",
        entry(
            "lesson-cccccccccccccccc",
            "active",
            &format!("{anchors}- **Strength:** 99\n"),
            "Keep the limit in step with the docs."
        )
    );
    let root = repository(&body, &[("src/limits.rs", code)]);

    let outcome = review(
        root.path(),
        None,
        "lesson-cccccccccccccccc",
        Action::Confirm,
        TODAY,
    )
    .unwrap();
    assert_eq!(
        (outcome.strength, outcome.last_verified.as_deref()),
        (100, Some(TODAY))
    );
    let capped = review(
        root.path(),
        None,
        "lesson-cccccccccccccccc",
        Action::Confirm,
        TODAY,
    )
    .unwrap();
    assert_eq!(
        capped.strength, 100,
        "strength stays inside the format's range"
    );
    assert_eq!(only(&root, "lesson-cccccccccccccccc").strength, 100);

    fs::write(
        root.path().join("src/limits.rs"),
        "fn limit() -> u32 {\n    20\n}\n",
    )
    .unwrap();
    let before = lessons(&root);
    let refused = review(
        root.path(),
        None,
        "lesson-cccccccccccccccc",
        Action::Confirm,
        TODAY,
    );
    assert!(refused.unwrap_err().contains("engram_anchor_not_current"));
    assert_eq!(lessons(&root), before);

    fs::remove_file(root.path().join("src/limits.rs")).unwrap();
    let missing = review(
        root.path(),
        None,
        "lesson-cccccccccccccccc",
        Action::Confirm,
        TODAY,
    );
    assert!(missing.unwrap_err().contains("engram_anchor_not_current"));
}

#[test]
fn reject_retires_a_pending_candidate_without_making_it_servable() {
    let body = format!(
        "# Project lessons\n{}",
        entry(
            "lesson-dddddddddddddddd",
            "candidate",
            "- **Triggers:** `check:unit`\n",
            "pending semantic review"
        )
    );
    let root = repository(&body, &[]);

    let confirm = review(
        root.path(),
        None,
        "lesson-dddddddddddddddd",
        Action::Confirm,
        TODAY,
    );
    assert!(confirm.unwrap_err().contains("engram_not_active"));

    let outcome = review(
        root.path(),
        None,
        "lesson-dddddddddddddddd",
        Action::Reject,
        TODAY,
    )
    .unwrap();
    assert_eq!(outcome.status, "resolved");
    let parsed = parse(&lessons(&root), Scope::Project);
    assert_eq!(
        parsed.invalid_entries, 0,
        "a rejected entry still reads back"
    );
    let entry = &parsed.entries[0];
    assert_eq!(entry.status, "resolved");
    assert_eq!(entry.lesson, "rejected in review on 2026-11-28");
    assert_eq!(entry.triggers, ["check:unit"]);
}

#[test]
fn unknown_and_secret_bearing_entries_are_never_edited() {
    let secret = entry(
        "lesson-eeeeeeeeeeeeeeee",
        "candidate",
        "",
        "Use token ghp_abcdefghijklmnopqrstuvwxyz0123456789 for the mirror.",
    );
    let root = repository(&format!("# Project lessons\n{secret}"), &[]);
    let before = lessons(&root);
    for id in ["lesson-eeeeeeeeeeeeeeee", "lesson-ffffffffffffffff"] {
        let refused = review(root.path(), None, id, Action::Accept, TODAY);
        assert!(refused.unwrap_err().contains("engram_not_found_or_invalid"));
    }
    assert_eq!(lessons(&root), before);
}
