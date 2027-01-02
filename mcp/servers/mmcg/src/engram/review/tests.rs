use super::*;
use std::fs;

const TODAY: &str = "2026-11-28";
const LESSONS: &str = ".mastermind/tasks/_lessons.md";
const BY: Reviewer<'static> = Reviewer {
    name: "Alina Glumova",
    today: TODAY,
    expected: None,
};

fn entry(id: &str, status: &str, extra: &str, lesson: &str) -> String {
    format!(
        "\n## {id}\n\n- **Created:** 2026-11-20\n- **Last seen:** 2026-11-27\n- **Occurrences:** 1\n- **Status:** {status}\n- **Task:** `042-limits`\n- **Kind:** `sync_rule`\n{extra}- **Provenance:** mastermind controller\n- **Evidence:** `.mastermind/tasks/042-limits/audit.json`\n- **Supersedes:** none\n- **Reusable lesson:** {lesson}\n"
    )
}

/// A repository and, beside it, the reviewer's home with the local
/// acceptance store.
struct Repo {
    dir: tempfile::TempDir,
}

impl Repo {
    fn path(&self) -> std::path::PathBuf {
        self.dir.path().join("repo")
    }

    fn home(&self) -> std::path::PathBuf {
        self.dir.path().join("home")
    }

    fn accepted(&self, id: &str) -> bool {
        only(self, id).servable(&Acceptances::under(Some(&self.home())))
    }
}

fn repository(lessons: &str, files: &[(&str, &str)]) -> Repo {
    let root = Repo {
        dir: tempfile::tempdir().unwrap(),
    };
    fs::create_dir_all(root.home()).unwrap();
    for (path, body) in files.iter().chain([&(LESSONS, lessons)]) {
        let path = root.path().join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, body).unwrap();
    }
    root
}

fn lessons(root: &Repo) -> String {
    fs::read_to_string(root.path().join(LESSONS)).unwrap()
}

fn only(root: &Repo, id: &str) -> Entry {
    parse(&lessons(root), Scope::Project)
        .entries
        .into_iter()
        .find(|entry| entry.id == id)
        .unwrap()
}

fn run(root: &Repo, id: &str, action: Action) -> Result<Outcome, String> {
    let expected = if action == Action::Reject {
        None
    } else {
        Some(describe(&root.path(), id)?)
    };
    review(
        &root.path(),
        None,
        Some(&root.home()),
        id,
        action,
        &Reviewer {
            expected: expected.as_ref(),
            ..BY
        },
    )
}

/// One anchored lesson about `src/limits.rs` as a candidate, with the lesson
/// already written.
fn anchored(status: &str) -> (Repo, &'static str) {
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
                "- **Last verified:** 2026-11-28\r\n- **Accepted by:** `Alina Glumova`\r\n- **Reusable lesson:** Bump",
            ),
        "only the reviewed fields change, with the file's own line endings"
    );
    // The acceptance is in the home store, never in the repository.
    assert!(root
        .home()
        .join(".mastermind/engram-accepted")
        .join(entry.acceptance_hash())
        .is_file());
    assert!(!after.contains(&entry.acceptance_hash()));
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
    assert!(!root.accepted(id));

    let confirm = run(&root, id, Action::Confirm);
    assert!(confirm.unwrap_err().contains("engram_not_accepted"));
    let outcome = run(&root, id, Action::Accept).unwrap();
    assert!(outcome.served);
    assert!(root.accepted(id));
}

#[test]
fn confirm_strengthens_an_accepted_lesson_and_refuses_one_whose_code_changed() {
    let (root, id) = anchored("candidate");
    run(&root, id, Action::Accept).unwrap();
    let accepted = only(&root, id).acceptance_hash();
    let store = root.home().join(".mastermind/engram-accepted");
    assert!(store.join(&accepted).is_file());

    let outcome = run(&root, id, Action::Confirm).unwrap();
    assert!(
        !store.join(&accepted).exists(),
        "the hash before the confirm is forgotten"
    );
    assert_eq!(
        (outcome.strength, outcome.last_verified.as_deref()),
        (100, Some(TODAY))
    );
    assert!(root.accepted(id), "confirm records the new hash");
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
    let err = refused.unwrap_err();
    assert!(err.contains("engram_anchor_not_current"), "{err}");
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
fn review_never_displays_raw_or_normalized_getenv_defaults() {
    let id = "lesson-eeeeeeeeeeeeeeee";
    for lesson in [
        "name = 'API_KEY'; os.getenv(name, 'sample')",
        "Use `d = {'token': os.getenv('FIELD', 'sample')}` here.",
        "from os import getenv as read; read('PASSWORD') or 'example'",
        "Example: import os as env; env.getenv('TOKEN', 'a' + 'b')",
        "Use `os.get\u{7}env('API_KEY', 'exam' + 'ple')` here.",
    ] {
        let before = entry(id, "candidate", "", lesson);
        let root = repository(&before, &[]);
        assert_eq!(
            describe(&root.path(), id).err().as_deref(),
            Some("engram_not_found_or_invalid")
        );
        assert!(run(&root, id, Action::Reject).is_err());
        assert_eq!(lessons(&root), before);
    }
}

#[test]
fn a_reviewer_name_that_could_break_the_field_is_refused() {
    let (root, id) = anchored("candidate");
    for name in ["", "a`b", "token: abcdefgh"] {
        let refused = review(
            &root.path(),
            None,
            Some(&root.home()),
            id,
            Action::Accept,
            &Reviewer {
                name,
                today: TODAY,
                expected: None,
            },
        );
        assert!(
            refused
                .unwrap_err()
                .contains("engram_reviewer_name_invalid"),
            "{name}"
        );
    }
}

#[test]
fn an_accept_in_another_home_does_not_serve_the_lesson_here() {
    let (root, id) = anchored("candidate");
    let elsewhere = tempfile::tempdir().unwrap();
    review(
        &root.path(),
        None,
        Some(elsewhere.path()),
        id,
        Action::Accept,
        &Reviewer {
            expected: Some(&describe(&root.path(), id).unwrap()),
            ..BY
        },
    )
    .unwrap();
    assert!(
        !root.accepted(id),
        "the store is per home, not per repository"
    );
    let outcome = run(&root, id, Action::Accept).unwrap();
    assert!(outcome.served);
}

#[test]
fn accept_refuses_a_lesson_anchored_to_a_secret_file() {
    let hash = super::super::hash_lines(&["API_KEY=x"]);
    for path in [".env", "config/.env.local", ".git/config", "deploy/id_rsa"] {
        let body = format!(
            "# Project lessons\n{}",
            entry(
                "lesson-7777777777777777",
                "candidate",
                &format!("- **Anchors:** `{path}#L1@{hash}`\n"),
                "Keep the key in step."
            )
        );
        let root = repository(&body, &[(path, "API_KEY=x\n")]);
        let refused = run(&root, "lesson-7777777777777777", Action::Accept);
        assert!(
            refused.unwrap_err().contains("engram_not_found_or_invalid"),
            "{path}"
        );
    }
}

#[test]
fn hashed_anchor_replaces_only_the_matching_controller_suggestion() {
    let root = repository(
        "",
        &[
            ("src/limits.rs", "fn limit() {}\n"),
            ("src/other.rs", "fn other() {}\n"),
        ],
    );
    assert!(std::process::Command::new("git")
        .args(["init", "-q"])
        .current_dir(root.path())
        .status()
        .unwrap()
        .success());
    super::super::set_test_home(Some(&root.home()));
    let scope = crate::spec::Frontmatter {
        creates: vec!["src/limits.rs".into()],
        ..Default::default()
    };
    let fixed = crate::lessons::FixedCheck {
        check_id: "unit".into(),
        failed_attempt: 1,
        failed_exit_code: Some(9),
        passed_attempt: 2,
    };
    crate::lessons::append_scoped_check_fixed_candidate(
        &root.path(),
        Path::new("spec.md"),
        Path::new("unit.json"),
        &fixed,
        Some(&scope),
    )
    .unwrap();
    let id = parse(&lessons(&root), Scope::Project).entries.remove(0).id;
    write_lesson(&root.path(), &id, "Keep the limit in sync.").unwrap();
    add_anchor(&root.path(), None, &id, "src/other.rs#L1").unwrap();
    assert!(only(&root, &id)
        .anchors
        .iter()
        .any(|a| a.render() == "src/limits.rs"));
    add_anchor(&root.path(), None, &id, "src/limits.rs#L1").unwrap();
    let entry = only(&root, &id);
    assert_eq!(entry.anchors.len(), 2);
    assert!(entry.anchors.iter().all(Anchor::hashed));
    let packet =
        auto::review_packet(&root.path(), None, Some(&root.home()), &id, 1_800_000_000).unwrap();
    assert!(
        packet.gate_failures.is_empty(),
        "{:?}",
        packet.gate_failures
    );
    assert!(!root.accepted(&id));
    super::super::set_test_home(None);
}

#[test]
fn explicit_selector_survives_anchoring_the_same_file() {
    let id = "lesson-aaaaaaaaaaaaaaaa";
    let body = entry(
        id,
        "candidate",
        "- **Anchors:** `src/limits.rs`\n",
        "Keep limits in sync.",
    )
    .replace("sync_rule", "check_failed_then_passed");
    let root = repository(&body, &[("src/limits.rs", "fn limit() {}\n")]);
    add_anchor(&root.path(), None, id, "src/limits.rs#L1").unwrap();
    let anchors = only(&root, id).anchors;
    assert_eq!(anchors.len(), 2);
    assert_eq!(anchors[0].render(), "src/limits.rs");
    assert!(anchors[1].hashed());
}

#[test]
fn a_python_anchor_can_be_accepted_only_while_the_whole_file_is_safe() {
    let id = "lesson-6666666666666666";
    let body = entry(
        id,
        "candidate",
        "",
        "Check the token type before advancing.",
    );
    let source = "def parse(tokens: list[TokenType] | None = None):\n    return tokens\n";
    let root = repository(&body, &[("parser.py", source)]);
    add_anchor(&root.path(), None, id, "parser.py#L2").unwrap();
    let before = lessons(&root);
    fs::write(
        root.path().join("parser.py"),
        source.replace("= None", "= 'DemoValue7'"),
    )
    .unwrap();
    assert_eq!(
        add_anchor(&root.path(), None, id, "parser.py#L1").unwrap_err(),
        "engram_anchor_path_refused"
    );
    assert!(run(&root, id, Action::Accept)
        .unwrap_err()
        .contains("engram_anchor_unchecked"));
    assert_eq!(lessons(&root), before);
    assert!(!root.accepted(id));
    fs::write(root.path().join("parser.py"), source).unwrap();
    assert!(run(&root, id, Action::Accept).unwrap().served);
}

#[test]
fn a_hidden_literal_blocks_writing_and_accepting_a_provider_anchor() {
    let id = "lesson-6666666666666666";
    let body = entry(id, "candidate", "", "Check the provider configuration.");
    let source = "import os\ndef connect(api_key: str):\n    api_key = api_key or os.getenv('API_KEY')\n    return Client(api_key=api_key)\n";
    let root = repository(&body, &[("client.py", source)]);
    add_anchor(&root.path(), None, id, "client.py#L4").unwrap();
    let before = lessons(&root);
    let path = root.path().join("client.py");
    fs::write(&path, format!("{source}api_key = load('x')\n")).unwrap();
    assert_eq!(
        add_anchor(&root.path(), None, id, "client.py#L2").unwrap_err(),
        "engram_anchor_path_refused"
    );
    assert_eq!(lessons(&root), before);
    assert!(run(&root, id, Action::Accept)
        .unwrap_err()
        .contains("engram_anchor_unchecked"));
    assert_eq!(lessons(&root), before);
    assert!(!root.accepted(id));
    fs::write(path, source).unwrap();
    assert!(run(&root, id, Action::Accept).unwrap().served);
}

#[test]
fn add_anchor_writes_the_hash_into_the_entry_and_refuses_secret_files() {
    let body = format!(
        "# Project lessons\n{}",
        entry(
            "lesson-6666666666666666",
            "candidate",
            "",
            "Keep the limit in step with the docs."
        )
    );
    let root = repository(
        &body,
        &[
            ("src/limits.rs", "fn limit() -> u32 {\n    10\n}\n"),
            (".env", "TOKEN=x\n"),
        ],
    );
    let outcome = add_anchor(
        &root.path(),
        None,
        "lesson-6666666666666666",
        "src/limits.rs#L1-L3",
    )
    .unwrap();
    let printed = serde_json::to_string(&outcome).unwrap();
    let hash = super::super::hash_lines(&["fn limit() -> u32 {", "    10", "}"]);
    assert!(
        !printed.contains(&hash),
        "the hash is not printed: {printed}"
    );
    assert_eq!(outcome.target, "src/limits.rs#L1-L3");
    assert!(lessons(&root).contains(&format!("- **Anchors:** `src/limits.rs#L1-L3@{hash}`\n")));
    assert!(
        run(&root, "lesson-6666666666666666", Action::Accept)
            .unwrap()
            .served
    );

    let before = lessons(&root);
    for target in [".env#L1", ".git/HEAD#L1", "certs/server.pem#L1"] {
        let refused = add_anchor(&root.path(), None, "lesson-6666666666666666", target);
        assert!(
            refused.unwrap_err().contains("engram_anchor_path_refused"),
            "{target}"
        );
    }
    assert_eq!(lessons(&root), before);
}

#[test]
fn an_accept_that_cannot_be_recorded_leaves_the_file_as_it_was() {
    let (root, id) = anchored("candidate");
    // A file where the store's directory should be makes every record fail.
    fs::create_dir_all(root.home().join(".mastermind")).unwrap();
    fs::write(root.home().join(".mastermind/engram-accepted"), "").unwrap();
    let before = lessons(&root);
    let error = run(&root, id, Action::Accept).unwrap_err();
    assert!(error.contains("engram_acceptance_not_recorded"), "{error}");
    assert_eq!(lessons(&root), before);
}

#[test]
fn write_lesson_fills_a_candidate_and_refuses_anything_else() {
    let (root, id) = anchored("candidate");
    let before = lessons(&root);
    for (text, code) in [
        ("", "engram_lesson_invalid"),
        ("pending semantic review", "engram_lesson_invalid"),
        ("one\ntwo", "engram_lesson_invalid"),
        (
            &"x".repeat(LESSON_MAX_CHARS + 1)[..],
            "engram_lesson_invalid",
        ),
        (
            "Log in with token: hunter2hunter2 first.",
            "engram_lesson_secret_like",
        ),
        (
            "value = 'sample'; os.getenv('TOKEN', value)",
            "engram_lesson_secret_like",
        ),
        (
            "settings['token'] = os.getenv('FIELD', 'sample')",
            "engram_lesson_secret_like",
        ),
        (
            "Set `from os import getenv as read; read('PASSWORD', 'a' + 'b')`.",
            "engram_lesson_secret_like",
        ),
        (
            "os.get\u{7}env('API_KEY', 'exam' + 'ple')",
            "engram_review_would_invalidate_entry",
        ),
        (
            "Example: token = os.getenv('FIELD', 'DemoValue7')",
            "engram_lesson_secret_like",
        ),
    ] {
        let error = write_lesson(&root.path(), id, text).unwrap_err();
        assert!(error.contains(code), "{text:?}: {error}");
    }
    assert_eq!(lessons(&root), before);

    let outcome = write_lesson(&root.path(), id, "Raise the limit only with the docs.").unwrap();
    assert_eq!(outcome.status, "candidate");
    let after = lessons(&root);
    assert_eq!(
        after,
        before.replace(
            "Keep the limit in step with the docs.",
            "Raise the limit only with the docs."
        )
    );

    let (active, id) = anchored("active");
    let error =
        write_lesson(&active.path(), id, "Raise the limit only with the docs.").unwrap_err();
    assert!(error.contains("engram_not_a_candidate"), "{error}");
}

#[test]
fn human_reviews_require_the_displayed_entry_and_refuse_changed_text() {
    for action in [Action::Accept, Action::Confirm] {
        let (root, id) = anchored("candidate");
        if action == Action::Confirm {
            run(&root, id, Action::Accept).unwrap();
        }
        let before = lessons(&root);
        let missing = review(&root.path(), None, Some(&root.home()), id, action, &BY).unwrap_err();
        assert!(missing.contains("engram_review_snapshot_missing"));
        assert_eq!(lessons(&root), before);
        let expected = describe(&root.path(), id).unwrap();
        assert!(expected
            .text
            .contains("Keep the limit in step with the docs."));
        let accepted_path = root.home().join(".mastermind/engram-accepted");
        let accepted_before = fs::read_dir(&accepted_path)
            .map(|files| {
                files
                    .map(|file| file.unwrap().file_name())
                    .collect::<std::collections::BTreeSet<_>>()
            })
            .unwrap_or_default();
        let changed = before.replace(
            "Keep the limit in step with the docs.",
            "The reviewed rule has changed.",
        );
        fs::write(root.path().join(LESSONS), &changed).unwrap();
        let refused = review(
            &root.path(),
            None,
            Some(&root.home()),
            id,
            action,
            &Reviewer {
                expected: Some(&expected),
                ..BY
            },
        )
        .unwrap_err();
        assert!(refused.contains("engram_review_changed"), "{refused}");
        assert_eq!(lessons(&root), changed);
        let accepted_after = fs::read_dir(&accepted_path)
            .map(|files| {
                files
                    .map(|file| file.unwrap().file_name())
                    .collect::<std::collections::BTreeSet<_>>()
            })
            .unwrap_or_default();
        assert_eq!(accepted_before, accepted_after);
        assert!(!root.accepted(id));
    }
}

#[test]
fn unrelated_entry_edits_do_not_invalidate_human_approval() {
    let (root, id) = anchored("candidate");
    let expected = describe(&root.path(), id).unwrap();
    let sibling = entry("lesson-other", "candidate", "", "Check another file.");
    fs::write(
        root.path().join(LESSONS),
        format!("{}{sibling}", lessons(&root)),
    )
    .unwrap();
    let result = review(
        &root.path(),
        None,
        Some(&root.home()),
        id,
        Action::Accept,
        &Reviewer {
            expected: Some(&expected),
            ..BY
        },
    )
    .unwrap();
    assert!(result.served);
    assert!(lessons(&root).ends_with(&sibling));
}

#[test]
fn every_review_lookup_reports_oversized_lessons_without_writing() {
    let id = "lesson-long";
    let body = format!(
        "# Project lessons\n{}",
        entry(id, "candidate", "", &"x".repeat(1440))
    );
    let root = repository(&body, &[("src/a.rs", "fn a() {}\n")]);
    let mut errors = vec![describe(&root.path(), id).err().unwrap()];
    errors.push(run(&root, id, Action::Reject).unwrap_err());
    errors.push(write_lesson(&root.path(), id, "A short replacement.").unwrap_err());
    errors.push(add_anchor(&root.path(), None, id, "src/a.rs#L1").unwrap_err());
    for error in errors {
        assert!(
            error.contains("Reusable lesson: 1440 characters"),
            "{error}"
        );
        assert!(error.contains("1000-character limit"), "{error}");
        assert!(!error.contains("xxxx"));
    }
    assert_eq!(lessons(&root), body);
    assert!(!root.home().join(".mastermind/engram-accepted").exists());
}
