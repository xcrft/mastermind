use super::*;
use std::fs;

const TODAY: &str = "2026-11-28";
const LESSONS: &str = ".mastermind/tasks/_lessons.md";
const BY: Reviewer<'static> = Reviewer {
    name: "Alina Glumova",
    today: TODAY,
};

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

fn run(root: &tempfile::TempDir, id: &str, action: Action) -> Result<Outcome, String> {
    review(root.path(), None, id, action, &BY)
}

/// One anchored lesson about `src/limits.rs` as a candidate, with the lesson
/// already written.
fn anchored(status: &str) -> (tempfile::TempDir, &'static str) {
    let code = "fn limit() -> u32 {\n    10\n}\n";
    let hash = super::super::hash_lines(&["fn limit() -> u32 {", "    10", "}"]);
    let anchors = format!("- **Anchors:** `src/limits.rs#L1-L3@{hash}`, `docs/*.md`\n");
    let body = format!(
        "# Project lessons\n{}",
        entry(
            "lesson-cccccccccccccccc",
            status,
            &format!("{anchors}- **Strength:** 99\n"),
            "Keep the limit in step with the docs."
        )
    );
    (
        repository(&body, &[("src/limits.rs", code)]),
        "lesson-cccccccccccccccc",
    )
}

#[test]
fn accept_needs_a_written_lesson_and_keeps_every_other_byte() {
    let other = entry(
        "lesson-bbbbbbbbbbbbbbbb",
        "resolved",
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

    let refused = run(&root, "lesson-aaaaaaaaaaaaaaaa", Action::Accept);
    assert!(refused.unwrap_err().contains("engram_lesson_pending"));
    assert_eq!(lessons(&root), before, "a refusal writes nothing");

    let written = before.replace(
        "pending semantic review",
        "Bump the API version in both files together.",
    );
    fs::write(root.path().join(LESSONS), &written).unwrap();
    let outcome = run(&root, "lesson-aaaaaaaaaaaaaaaa", Action::Accept).unwrap();
    assert_eq!(outcome.status, "active");
    assert!(outcome.served);
    assert_eq!(outcome.last_verified.as_deref(), Some(TODAY));
    assert_eq!(outcome.accepted_by.as_deref(), Some("Alina Glumova"));

    let entry = only(&root, "lesson-aaaaaaaaaaaaaaaa");
    let after = lessons(&root);
    assert_eq!(
        after,
        written
            .replace("- **Status:** candidate\r\n", "- **Status:** active\r\n")
            .replace(
                "- **Reusable lesson:** Bump",
                &format!(
                    "- **Last verified:** 2026-11-28\r\n- **Accepted hash:** {}\r\n- **Accepted by:** `Alina Glumova`\r\n- **Reusable lesson:** Bump",
                    entry.acceptance_hash()
                ),
            ),
        "only the reviewed fields change, with the file's own line endings"
    );
    assert!(after.ends_with(&crlf(&other)));

    let again = run(&root, "lesson-aaaaaaaaaaaaaaaa", Action::Accept);
    assert!(again.unwrap_err().contains("engram_already_accepted"));
}

#[test]
fn accept_refuses_a_lesson_whose_anchored_code_changed_or_is_gone() {
    let (root, id) = anchored("candidate");
    fs::write(
        root.path().join("src/limits.rs"),
        "fn limit() -> u32 {\n    20\n}\n",
    )
    .unwrap();
    let before = lessons(&root);
    let refused = run(&root, id, Action::Accept);
    assert!(refused.unwrap_err().contains("engram_anchor_not_current"));
    assert_eq!(lessons(&root), before);

    fs::remove_file(root.path().join("src/limits.rs")).unwrap();
    let missing = run(&root, id, Action::Accept);
    assert!(missing.unwrap_err().contains("engram_anchor_not_current"));
    assert_eq!(lessons(&root), before);
}

#[test]
fn accept_refuses_an_anchor_it_could_not_check() {
    let body = format!(
        "# Project lessons\n{}",
        entry(
            "lesson-9999999999999999",
            "candidate",
            "- **Anchors:** `src/limits.rs#limit@0123456789abcdef`\n",
            "Keep the limit in step with the docs."
        )
    );
    let root = repository(&body, &[("src/limits.rs", "fn limit() {}\n")]);
    let before = lessons(&root);
    // Symbol anchors need the index, and there is none here.
    let refused = run(&root, "lesson-9999999999999999", Action::Accept);
    assert!(refused.unwrap_err().contains("engram_anchor_unchecked"));
    assert_eq!(lessons(&root), before);
}

#[test]
fn an_edited_active_lesson_is_bound_again_only_by_accept() {
    let (root, id) = anchored("candidate");
    run(&root, id, Action::Accept).unwrap();
    let edited = lessons(&root).replace("in step with the docs", "at 10 forever");
    fs::write(root.path().join(LESSONS), &edited).unwrap();
    assert!(!only(&root, id).servable());

    let confirm = run(&root, id, Action::Confirm);
    assert!(confirm.unwrap_err().contains("engram_not_accepted"));
    let outcome = run(&root, id, Action::Accept).unwrap();
    assert!(outcome.served);
    assert!(only(&root, id).servable());
    assert_eq!(
        lessons(&root).matches("- **Accepted hash:**").count(),
        1,
        "the hash is replaced, not added twice"
    );
}

#[test]
fn confirm_strengthens_an_accepted_lesson_and_refuses_one_whose_code_changed() {
    let (root, id) = anchored("candidate");
    run(&root, id, Action::Accept).unwrap();

    let outcome = run(&root, id, Action::Confirm).unwrap();
    assert_eq!(
        (outcome.strength, outcome.last_verified.as_deref()),
        (100, Some(TODAY))
    );
    let capped = run(&root, id, Action::Confirm).unwrap();
    assert_eq!(
        capped.strength, 100,
        "strength stays inside the format's range"
    );
    assert!(capped.served, "confirm keeps the acceptance");

    fs::write(
        root.path().join("src/limits.rs"),
        "fn limit() -> u32 {\n    20\n}\n",
    )
    .unwrap();
    let before = lessons(&root);
    let refused = run(&root, id, Action::Confirm);
    assert!(refused.unwrap_err().contains("engram_anchor_not_current"));
    assert_eq!(lessons(&root), before);

    fs::remove_file(root.path().join("src/limits.rs")).unwrap();
    let missing = run(&root, id, Action::Confirm);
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

    let confirm = run(&root, "lesson-dddddddddddddddd", Action::Confirm);
    assert!(confirm.unwrap_err().contains("engram_not_accepted"));

    let outcome = run(&root, "lesson-dddddddddddddddd", Action::Reject).unwrap();
    assert_eq!(outcome.status, "resolved");
    assert!(!outcome.served);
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
        "Clone https://deploy:hunter2hunter2@git.example.com/repo.git first.",
    );
    let root = repository(&format!("# Project lessons\n{secret}"), &[]);
    let before = lessons(&root);
    for id in ["lesson-eeeeeeeeeeeeeeee", "lesson-ffffffffffffffff"] {
        let refused = run(&root, id, Action::Accept);
        assert!(refused.unwrap_err().contains("engram_not_found_or_invalid"));
    }
    assert_eq!(lessons(&root), before);
}

#[test]
fn a_reviewer_name_that_could_break_the_field_is_refused() {
    let (root, id) = anchored("candidate");
    for name in ["", "a`b", "token: abcdefgh"] {
        let refused = review(
            root.path(),
            None,
            id,
            Action::Accept,
            &Reviewer { name, today: TODAY },
        );
        assert!(
            refused
                .unwrap_err()
                .contains("engram_reviewer_name_invalid"),
            "{name}"
        );
    }
}
