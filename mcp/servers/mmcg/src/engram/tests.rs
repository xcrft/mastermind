use super::*;
use std::fs;

const TODAY: &str = "2026-11-28";

fn today() -> i64 {
    days_from_ymd(TODAY).unwrap()
}

/// An entry as a person left it.
fn entry(id: &str, status: &str, extra: &str) -> String {
    format!(
        "\n## {id}\n\n- **Created:** 2026-11-20\n- **Last seen:** 2026-11-27\n- **Occurrences:** 1\n- **Status:** {status}\n- **Task:** `042-limits`\n- **Kind:** `sync_rule`\n{extra}- **Provenance:** planner review\n- **Evidence:** `.mastermind/tasks/042-limits/audit.json`\n- **Supersedes:** none\n- **Reusable lesson:** Bump the API version in both files together.\n"
    )
}

/// Rank with every active entry of `sources` accepted on this machine, as if
/// a person had run `engram accept` on each.
fn rank_accepted(
    sources: Vec<Source>,
    selection: &Selection,
    checker: &mut AnchorChecker<'_>,
    today: i64,
) -> (Vec<EngramView>, Counts) {
    let home = tempfile::tempdir().unwrap();
    let acceptances = Acceptances::under(Some(home.path()));
    for source in &sources {
        for entry in &source.parsed.entries {
            if entry.status == "active" {
                acceptances.record(&entry.acceptance_hash()).unwrap();
            }
        }
    }
    rank(
        sources,
        selection,
        checker,
        &acceptances,
        today,
        Delivery::Lessons,
    )
}

fn selection(paths: &[&str], symbols: &[&str], triggers: &[&str]) -> Selection {
    Selection::new(
        paths.iter().map(|value| value.to_string()).collect(),
        symbols.iter().map(|value| value.to_string()).collect(),
        triggers.iter().map(|value| value.to_string()).collect(),
        ScopeFilter::All,
        DEFAULT_TOP,
    )
    .unwrap()
}

fn source(body: &str, scope: Scope) -> Source {
    Source {
        report: ScopeReport::status("ok"),
        parsed: parse(body, scope),
        path: PROJECT_LESSONS_PATH.to_owned(),
    }
}

fn repository(files: &[(&str, &str)]) -> tempfile::TempDir {
    let root = tempfile::tempdir().unwrap();
    for (path, body) in files {
        let path = root.path().join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, body).unwrap();
    }
    root
}

fn lines_anchor(root: &Path, path: &str, start: u32, end: u32) -> String {
    anchor_for(
        root,
        None,
        &AnchorTarget::Lines {
            path: path.into(),
            start,
            end,
        },
    )
    .unwrap()
    .render()
}

#[test]
fn reviewed_entry_fields_are_read_from_the_lessons_format() {
    let body = format!(
        "# Project lessons\n{}",
        entry(
            "lesson-1",
            "active",
            "- **Anchors:** `src/a.rs#L2-L3@0123456789abcdef`, `src/a.rs#open@fedcba9876543210`, `docs/api/**`\n- **Triggers:** `check:api-version`, `error:E0502`\n- **Strength:** 4\n- **Last verified:** 2026-11-27\n"
        )
    );
    let parsed = parse(&body, Scope::Project);
    assert_eq!(parsed.invalid_entries, 0);
    let entry = &parsed.entries[0];
    assert_eq!(entry.id, "lesson-1");
    assert_eq!(entry.status, "active");
    assert_eq!(entry.kind, "sync_rule");
    assert_eq!(entry.task.as_deref(), Some("042-limits"));
    assert_eq!(entry.strength, 4);
    assert_eq!(entry.last_verified.as_deref(), Some("2026-11-27"));
    assert_eq!(entry.triggers, ["check:api-version", "error:E0502"]);
    assert_eq!(
        entry.anchors,
        [
            Anchor::Lines {
                path: "src/a.rs".into(),
                start: 2,
                end: 3,
                hash: "0123456789abcdef".into()
            },
            Anchor::Symbol {
                path: "src/a.rs".into(),
                name: "open".into(),
                hash: "fedcba9876543210".into()
            },
            Anchor::Selector {
                pattern: "docs/api/**".into()
            },
        ]
    );
    assert_eq!(entry.source_line, 3);
}

#[test]
fn controller_candidates_and_pending_lessons() {
    let pending = |status| {
        entry("lesson-0123456789abcdef", status, "").replace(
            "Bump the API version in both files together.",
            "pending semantic review",
        )
    };
    // The controller writes this exact shape. It is counted as a candidate.
    let parsed = parse(&pending("candidate"), Scope::Project);
    assert_eq!(parsed.invalid_entries, 0);
    assert_eq!(parsed.entries[0].strength, 1);
    assert!(parsed.entries[0].anchors.is_empty());
    // An active entry must carry a reviewed lesson.
    let parsed = parse(&pending("active"), Scope::Project);
    assert!(parsed.entries.is_empty());
    assert_eq!(parsed.invalid_entries, 1);
}

#[test]
fn ambiguous_or_prose_fields_make_the_entry_invalid() {
    for extra in [
        "- **Anchors:** see src/a.rs line 3\n",
        "- **Strength:** 4\n- **Strength:** 9\n",
        "- **Strength:** 101\n",
        "- **Last verified:** yesterday\n",
    ] {
        let parsed = parse(&entry("lesson-1", "active", extra), Scope::Project);
        assert!(parsed.entries.is_empty(), "{extra}");
        assert_eq!(parsed.invalid_entries, 1, "{extra}");
    }
    let parsed = parse(
        &entry("lesson-1", "active", "- **Status:** active\n"),
        Scope::Project,
    );
    assert!(parsed.entries.is_empty());
}

#[test]
fn entries_quoted_in_a_code_block_are_not_entries() {
    let body = format!(
        "# Project lessons\n\n```markdown\n{}```\n",
        entry("lesson-1", "active", "")
    );
    let parsed = parse(&body, Scope::Project);
    assert!(parsed.entries.is_empty());
    assert_eq!(parsed.invalid_entries, 0);
}

#[test]
fn lesson_fields_do_not_share_python_aliases() {
    let body = entry(
        "lesson-1",
        "active",
        "- **Observed:** from os import getenv as read\n- **Cause:** read('TOKEN', 'example')\n",
    );
    let parsed = parse(&body, Scope::Project);
    assert_eq!(parsed.entries.len(), 1);
    assert_eq!(parsed.omitted_secret, 0);
}

#[test]
fn an_entry_with_a_secret_looking_value_is_left_out_whole() {
    for extra in [
        "- **Triggers:** `command:curl -H 'Authorization: Bearer abcdefghijklmnopqrstuvwxyz0123456789'`\n",
        "- **Anchors:** `ghp_abcdefghijklmnopqrstuvwxyz0123456789`\n",
        "- **Observed:** API_KEY=sk-privatevalue1234567890\n",
        "- **Observed:** name = 'API_KEY'; os.getenv(name, 'sample')\n",
        "- **Observed:** settings['token'] = os.getenv('FIELD', 'sample')\n",
        "- **Observed:** import os as env; env.getenv('DB_PASSWORD', 'a' + 'b')\n",
        "- **Observed:** Use `from os import getenv as read; read('DEPLOY_TOKEN') or 'fallback'`.\n",
        "- **Observed:** Set `os.getenv('DEPLOY_TOKEN', default='DemoValue7')` here.\n",
    ] {
        let body = format!(
            "{}{}",
            entry("lesson-1", "active", extra),
            entry("lesson-2", "active", "")
        );
        let parsed = parse(&body, Scope::Project);
        assert_eq!(parsed.omitted_secret, 1, "{extra}");
        assert_eq!(
            parsed.entries.iter().map(|e| e.id.as_str()).collect::<Vec<_>>(),
            ["lesson-2"]
        );
    }
}

#[test]
fn personal_entries_keep_selectors_and_refuse_hashed_anchors() {
    let body = entry(
        "lesson-1",
        "active",
        "- **Anchors:** `src/a.rs#L1@0123456789abcdef`, `**/*.rs`\n",
    );
    let parsed = parse(&body, Scope::Personal);
    assert_eq!(parsed.invalid_anchors, 1);
    assert_eq!(
        parsed.entries[0].anchors,
        [Anchor::Selector {
            pattern: "**/*.rs".into()
        }]
    );
}

#[test]
fn anchor_paths_cannot_leave_the_repository() {
    for raw in [
        "../outside.rs#L1@0123456789abcdef",
        "/etc/passwd#L1@0123456789abcdef",
        "src/../../x.rs#L1@0123456789abcdef",
        "src\\a.rs#L1@0123456789abcdef",
        "../**",
        "/abs/**",
    ] {
        assert!(parse_anchor(raw).is_err(), "{raw}");
    }
    assert_eq!(
        parse_anchor("src/a.rs#L3@0123456789ABCDEF"),
        Err(AnchorError::Hash)
    );
    assert_eq!(
        parse_anchor("src/a.rs#L3-L2@0123456789abcdef"),
        Err(AnchorError::Fragment)
    );
    assert!(Selection::new(vec!["../x".into()], vec![], vec![], ScopeFilter::All, 8).is_err());
    assert!(Selection::new(vec![], vec![], vec!["shell:rm".into()], ScopeFilter::All, 8).is_err());
}

#[test]
fn anchors_are_verified_changed_or_missing_against_the_current_files() {
    let root = repository(&[("src/a.rs", "fn a() {}\nfn b() {\n    1\n}\n")]);
    let anchor = lines_anchor(root.path(), "src/a.rs", 2, 4);
    let past_end = "src/a.rs#L4-L9@0123456789abcdef";
    let gone = "src/gone.rs#L1@0123456789abcdef";
    let mut checker = AnchorChecker::new(Some(root.path()), None);
    assert_eq!(
        checker.check(&parse_anchor(&anchor).unwrap()),
        AnchorStatus::Verified
    );
    assert_eq!(
        checker.check(&parse_anchor(past_end).unwrap()),
        AnchorStatus::Missing
    );
    assert_eq!(
        checker.check(&parse_anchor(gone).unwrap()),
        AnchorStatus::Missing
    );

    // CRLF checkouts hash the same as LF ones.
    fs::write(
        root.path().join("src/a.rs"),
        "fn a() {}\r\nfn b() {\r\n    1\r\n}\r\n",
    )
    .unwrap();
    let mut checker = AnchorChecker::new(Some(root.path()), None);
    assert_eq!(
        checker.check(&parse_anchor(&anchor).unwrap()),
        AnchorStatus::Verified
    );

    fs::write(
        root.path().join("src/a.rs"),
        "fn a() {}\nfn b() {\n    2\n}\n",
    )
    .unwrap();
    let mut checker = AnchorChecker::new(Some(root.path()), None);
    assert_eq!(
        checker.check(&parse_anchor(&anchor).unwrap()),
        AnchorStatus::Changed
    );
}

#[cfg(unix)]
#[test]
fn an_anchor_through_a_symlink_is_not_read() {
    let outside = repository(&[("secret.txt", "outside\n")]);
    let root = repository(&[]);
    std::os::unix::fs::symlink(
        outside.path().join("secret.txt"),
        root.path().join("link.rs"),
    )
    .unwrap();
    let anchor = format!("link.rs#L1@{}", hash_lines(&["outside"]));
    let mut checker = AnchorChecker::new(Some(root.path()), None);
    assert_eq!(
        checker.check(&parse_anchor(&anchor).unwrap()),
        AnchorStatus::Unchecked
    );
}

#[test]
fn changed_anchors_rank_below_verified_ones_and_are_flagged() {
    let root = repository(&[("src/a.rs", "one\ntwo\n"), ("src/b.rs", "three\n")]);
    let fresh = lines_anchor(root.path(), "src/a.rs", 1, 2);
    let body = format!(
        "{}{}",
        entry(
            "lesson-changed",
            "active",
            "- **Anchors:** `src/b.rs#L1@0123456789abcdef`\n- **Strength:** 3\n"
        ),
        entry(
            "lesson-fresh",
            "active",
            &format!("- **Anchors:** `{fresh}`\n- **Strength:** 1\n")
        )
    );
    let mut checker = AnchorChecker::new(Some(root.path()), None);
    let (views, counts) = rank_accepted(
        vec![source(&body, Scope::Project)],
        &selection(&["src"], &[], &[]),
        &mut checker,
        today(),
    );
    let ids: Vec<_> = views.iter().map(|view| view.id.as_str()).collect();
    // Strength 3 times 0.25 is below strength 1 that still verifies.
    assert_eq!(ids, ["lesson-fresh", "lesson-changed"]);
    assert!(!views[0].needs_reverify);
    assert!(views[1].needs_reverify);
    assert_eq!(views[1].anchors[0].status, AnchorStatus::Changed);
    // Only match or mismatch leaves the checker, never the file's hash.
    let served = serde_json::to_string(&views).unwrap();
    assert!(!served.contains(&hash_lines(&["three"])), "{served}");
    assert_eq!(counts.needs_reverify, 1);
}

#[test]
fn only_active_entries_in_the_selection_are_served() {
    let body = format!(
        "{}{}{}{}",
        entry("lesson-active", "active", "- **Triggers:** `check:lint`\n"),
        entry(
            "lesson-candidate",
            "candidate",
            "- **Triggers:** `check:lint`\n"
        ),
        entry(
            "lesson-resolved",
            "resolved",
            "- **Triggers:** `check:lint`\n"
        ),
        entry("lesson-other", "active", "- **Triggers:** `check:test`\n"),
    );
    let mut checker = AnchorChecker::new(None, None);
    let (views, counts) = rank_accepted(
        vec![source(&body, Scope::Project)],
        &selection(&[], &[], &["check:lint"]),
        &mut checker,
        today(),
    );
    assert_eq!(
        views
            .iter()
            .map(|view| view.id.as_str())
            .collect::<Vec<_>>(),
        ["lesson-active"]
    );
    assert_eq!(views[0].matched, ["trigger:check:lint"]);
    assert_eq!(
        (counts.active, counts.candidate, counts.resolved),
        (2, 1, 1)
    );
}

#[test]
fn strength_decays_with_a_ninety_day_half_life() {
    let old = entry("lesson-old", "active", "- **Strength:** 2\n").replace(
        "- **Created:** 2026-11-20\n- **Last seen:** 2026-11-27",
        "- **Created:** 2026-06-01\n- **Last seen:** 2026-06-01",
    );
    let body = format!("{old}{}", entry("lesson-new", "active", ""));
    let mut checker = AnchorChecker::new(None, None);
    let (views, _) = rank_accepted(
        vec![source(&body, Scope::Project)],
        &selection(&[], &[], &[]),
        &mut checker,
        today(),
    );
    // 2026-06-01 is 180 days before 2026-11-28, so strength 2 is down to 0.5.
    // Strength 1 seen yesterday still counts for more.
    assert_eq!(
        views
            .iter()
            .map(|view| view.id.as_str())
            .collect::<Vec<_>>(),
        ["lesson-new", "lesson-old"]
    );
    assert_eq!(views[1].effective_strength, 0.5);
    // A later `Last verified` date restarts the decay.
    let verified = old.replace(
        "- **Strength:** 2\n",
        "- **Strength:** 2\n- **Last verified:** 2026-11-28\n",
    );
    let body = format!("{verified}{}", entry("lesson-new", "active", ""));
    let (views, _) = rank_accepted(
        vec![source(&body, Scope::Project)],
        &selection(&[], &[], &[]),
        &mut checker,
        today(),
    );
    assert_eq!(views[0].id, "lesson-old");
    assert_eq!(views[0].effective_strength, 2.0);
}

#[test]
fn path_selectors_match_globs_and_directories() {
    let body = format!(
        "{}{}",
        entry("lesson-glob", "active", "- **Anchors:** `docs/**/*.md`\n"),
        entry("lesson-dir", "active", "- **Anchors:** `src/store`\n"),
    );
    let ranked = |paths: &[&str]| {
        let mut checker = AnchorChecker::new(None, None);
        rank_accepted(
            vec![source(&body, Scope::Project)],
            &selection(paths, &[], &[]),
            &mut checker,
            today(),
        )
        .0
        .into_iter()
        .map(|view| view.id)
        .collect::<Vec<_>>()
    };
    assert_eq!(ranked(&["docs/api/v1.md"]), ["lesson-glob"]);
    assert_eq!(ranked(&["src/store/sql.rs"]), ["lesson-dir"]);
    assert_eq!(ranked(&["src"]), ["lesson-dir"]);
    assert!(ranked(&["src/storefront.rs"]).is_empty());
}

#[test]
fn ymd_round_trips_through_days() {
    assert_eq!(days_from_ymd("1970-01-01"), Some(0));
    assert_eq!(days_from_ymd("2024-02-29"), Some(19_782));
    assert_eq!(days_from_ymd("2023-02-29"), None);
    assert_eq!(days_from_ymd("2026-13-01"), None);
    assert_eq!(
        crate::lessons::ymd_from_unix(days_from_ymd("2026-11-28").unwrap() as u64 * 86_400),
        "2026-11-28"
    );
}

fn index(root: &Path) -> Store {
    let mut store = Store::open(root.join(".mastermind/mmcg.db")).unwrap();
    crate::indexer::Indexer::new(root)
        .index_all(&mut store, true)
        .unwrap();
    store
}

#[test]
fn getenv_default_refuses_both_anchor_kinds_outside_the_call() {
    let path = "src/settings.py";
    let function = "def unrelated(): pass";
    let safe = format!("{function}\ntoken = os.getenv('FIELD')\n");
    let root = repository(&[(path, &safe)]);
    let store = index(root.path());
    for fragment in ["L1-L1", "unrelated"] {
        let raw = format!("{path}#{fragment}");
        let target = parse_target(&raw).unwrap();
        let correct = anchor_for(root.path(), Some(&store), &target).unwrap();
        let wrong = parse_anchor(&format!("{raw}@0000000000000000")).unwrap();
        for lookup in [
            "name = 'API_KEY'\nx = os.getenv(name, 'sample')",
            "value = 'sample'\nx = os.getenv('PASSWORD', value)",
            "settings['token'] = os.getenv('FIELD', 'sample')",
            "settings = {'token': os.getenv('FIELD', 'sample')}",
            "token = os.getenv('FIELD', 'DemoValue7')",
            "from os import getenv as read\nx = read('API_' + 'KEY', 'a' 'b')",
            "import os as env\nself.token = env.getenv(name) or 'example'",
            "x = os.getenv('PASSWORD', fallback if ready else 'example')",
            "x = os.getenv(\n    'API_KEY',\n    default='DemoValue7',\n)",
        ] {
            fs::write(root.path().join(path), format!("{function}\n{lookup}\n")).unwrap();
            let mut checker = AnchorChecker::new(Some(root.path()), Some(&store));
            assert_eq!(checker.check(&correct), AnchorStatus::Unchecked);
            assert_eq!(checker.check(&wrong), AnchorStatus::Unchecked);
            assert_eq!(
                anchor_for(root.path(), Some(&store), &target),
                Err("engram_anchor_path_refused")
            );
        }
        fs::write(root.path().join(path), &safe).unwrap();
    }
}

#[test]
fn typed_api_key_anchors_stop_verifying_when_another_line_contains_a_secret() {
    let path = "src/client.py";
    let safe = "def connect(api_key: str):\n    return Client(api_key=api_key)\n";
    let root = repository(&[(path, safe)]);
    let store = index(root.path());
    for fragment in ["L2-L2", "connect"] {
        let raw = format!("{path}#{fragment}");
        let target = parse_target(&raw).unwrap();
        let correct = anchor_for(root.path(), Some(&store), &target).unwrap();
        let wrong = parse_anchor(&format!("{raw}@0000000000000000")).unwrap();
        let mut checker = AnchorChecker::new(Some(root.path()), Some(&store));
        assert_eq!(checker.check(&correct), AnchorStatus::Verified);
        assert_eq!(checker.check(&wrong), AnchorStatus::Changed);
        for extra in ["# npm_abcdefghijklmnop", "config = {'password': load('x')}"] {
            fs::write(root.path().join(path), format!("{safe}{extra}\n")).unwrap();
            let mut checker = AnchorChecker::new(Some(root.path()), Some(&store));
            assert_eq!(checker.check(&correct), AnchorStatus::Unchecked);
            assert_eq!(checker.check(&wrong), AnchorStatus::Unchecked);
            assert_eq!(
                anchor_for(root.path(), Some(&store), &target),
                Err("engram_anchor_path_refused")
            );
        }
        fs::write(root.path().join(path), safe).unwrap();
    }
}

#[test]
fn python_parser_anchors_track_changes_but_never_confirm_guesses_in_a_refused_file() {
    let path = "src/parser.py";
    let pool =
        "RANDSTR_CHAR_POOL = '0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz'";
    let code = format!("def parse(self):\r\n    π = 1; token = self._curr\r\n{pool}\r\n");
    let root = repository(&[(path, &code)]);
    let store = index(root.path());
    let mut anchors = Vec::new();
    let body = ["def parse(self):", "    π = 1; token = self._curr"];
    for (fragment, hash) in [
        ("L1-L3", hash_lines(&[body[0], body[1], pool])),
        ("parse", hash_lines(&body)),
    ] {
        let target = parse_target(&format!("{path}#{fragment}")).unwrap();
        let anchor = anchor_for(root.path(), Some(&store), &target).unwrap();
        assert_eq!(anchor.render(), format!("{path}#{fragment}@{hash}"));
        anchors.push((target, anchor));
    }

    for (source, expected) in [
        (code.to_owned(), AnchorStatus::Verified),
        (code.replace("_curr", "_prev"), AnchorStatus::Changed),
        (format!("{code}# {pool}\n"), AnchorStatus::Unchecked),
        (
            format!("{code}token = 'DemoValue7'\n"),
            AnchorStatus::Unchecked,
        ),
        (
            format!("{code}if (password := 'DemoValue7'): pass\n"),
            AnchorStatus::Unchecked,
        ),
        (
            format!("{code}message = f\"{{(password := 'DemoValue7')}}\"\n"),
            AnchorStatus::Unchecked,
        ),
    ] {
        fs::write(root.path().join(path), source).unwrap();
        let mut checker = AnchorChecker::new(Some(root.path()), Some(&store));
        for (target, anchor) in &anchors {
            assert_eq!(checker.check(anchor), expected);
            if expected == AnchorStatus::Unchecked {
                let mut wrong = anchor.clone();
                match &mut wrong {
                    Anchor::Lines { hash, .. } | Anchor::Symbol { hash, .. } => {
                        *hash = "0".repeat(16)
                    }
                    Anchor::Selector { .. } => unreachable!(),
                }
                assert_eq!(checker.check(&wrong), AnchorStatus::Unchecked);
                assert_eq!(
                    anchor_for(root.path(), Some(&store), target),
                    Err("engram_anchor_path_refused")
                );
            }
        }
    }
}

#[test]
fn project_lessons_are_read_live_and_symbol_anchors_track_edits() {
    let root = repository(&[
        ("src/lib.rs", "pub fn rate_limit() -> u32 {\n    10\n}\n"),
        (".mastermind/tasks/_lessons.md", "# Project lessons\n"),
    ]);
    let store = index(root.path());
    let anchor = anchor_for(
        root.path(),
        Some(&store),
        &AnchorTarget::Symbol {
            path: "src/lib.rs".into(),
            name: "rate_limit".into(),
        },
    )
    .unwrap()
    .render();
    let lessons = format!(
        "# Project lessons\n{}{}",
        entry(
            "lesson-1",
            "active",
            &format!("- **Anchors:** `{anchor}`\n- **Triggers:** `check:limits`\n")
        ),
        entry("lesson-2", "candidate", "- **Triggers:** `check:limits`\n")
    );
    fs::write(root.path().join(PROJECT_LESSONS_PATH), &lessons).unwrap();
    let home = tempfile::tempdir().unwrap();
    accept_all_for_tests(&lessons, home.path());
    // No index run after the edit: the lessons are read from the file.
    let packet = select(
        &store,
        Some(home.path()),
        &selection(&[], &["rate_limit"], &[]),
        today(),
    );
    assert_eq!(packet.project.status, "ok");
    assert_eq!(packet.project.freshness, Some("live"));
    assert_eq!(packet.engrams.len(), 1);
    assert_eq!(packet.engrams[0].anchors[0].status, AnchorStatus::Verified);
    assert_eq!(packet.counts.candidate, 1);

    // A lesson deleted after indexing is gone at once, with the index as it
    // was when the lesson still existed.
    drop(store);
    let store = index(root.path());
    fs::write(
        root.path().join(PROJECT_LESSONS_PATH),
        "# Project lessons\n",
    )
    .unwrap();
    let packet = select(
        &store,
        Some(home.path()),
        &selection(&[], &["rate_limit"], &[]),
        today(),
    );
    assert!(packet.engrams.is_empty());
    fs::remove_file(root.path().join(PROJECT_LESSONS_PATH)).unwrap();
    let packet = select(
        &store,
        Some(home.path()),
        &selection(&[], &["rate_limit"], &[]),
        today(),
    );
    assert_eq!(packet.project.status, "absent");
    assert!(packet.engrams.is_empty());

    fs::write(root.path().join(PROJECT_LESSONS_PATH), &lessons).unwrap();
    fs::write(
        root.path().join("src/lib.rs"),
        "pub fn rate_limit() -> u32 {\n    20\n}\n",
    )
    .unwrap();
    drop(store);
    let store = index(root.path());
    let packet = select(
        &store,
        Some(home.path()),
        &selection(&[], &["rate_limit"], &[]),
        today(),
    );
    assert_eq!(packet.engrams[0].anchors[0].status, AnchorStatus::Changed);
    assert!(packet.engrams[0].needs_reverify);

    fs::write(root.path().join("src/lib.rs"), "pub fn renamed() {}\n").unwrap();
    drop(store);
    let store = index(root.path());
    let packet = select(
        &store,
        Some(home.path()),
        &selection(&[], &["rate_limit"], &[]),
        today(),
    );
    assert_eq!(packet.engrams[0].anchors[0].status, AnchorStatus::Missing);
}

#[test]
fn an_edited_lesson_is_not_served_until_it_is_accepted_again() {
    let body = entry("lesson-1", "active", "- **Triggers:** `check:lint`\n");
    let home = tempfile::tempdir().unwrap();
    let acceptances = Acceptances::under(Some(home.path()));
    let serve = |body: &str| {
        let mut checker = AnchorChecker::new(None, None);
        let (views, counts) = rank(
            vec![source(body, Scope::Project)],
            &selection(&[], &[], &["check:lint"]),
            &mut checker,
            &acceptances,
            today(),
            Delivery::Lessons,
        );
        (views.len(), counts.unaccepted)
    };
    // Status typed by hand, with nothing in the local store.
    assert_eq!(serve(&body), (0, 1));
    accept_all_for_tests(&body, home.path());
    assert_eq!(serve(&body), (1, 0));
    // Every served field is bound: text, anchors, triggers, task, strength,
    // each date and the reviewer's name.
    for edited in [
        body.replace("both files together", "every file, then push"),
        body.replace(
            "- **Triggers:**",
            "- **Anchors:** `src/**`\n- **Triggers:**",
        ),
        body.replace("`check:lint`", "`check:lint`, `check:deploy`"),
        body.replace("`042-limits`\n- **Kind:**", "`043-other`\n- **Kind:**"),
        body.replace("- **Triggers:**", "- **Strength:** 5\n- **Triggers:**"),
        body.replace(
            "- **Triggers:**",
            "- **Last verified:** 2026-11-28\n- **Triggers:**",
        ),
        body.replace("2026-11-20", "2026-11-21"),
        body.replace("2026-11-27", "2026-11-28"),
        body.replace(
            "- **Triggers:**",
            "- **Accepted by:** `Someone`\n- **Triggers:**",
        ),
    ] {
        assert_eq!(serve(&edited), (0, 1), "{edited}");
    }
}

#[test]
fn a_committed_active_lesson_with_a_forged_hash_is_not_served_in_a_fresh_clone() {
    // A repository author commits an active lesson with the hash the old
    // format trusted, and even the hash this version computes.
    let plain = entry("lesson-forged", "active", "- **Triggers:** `check:lint`\n");
    let hash = parse(&plain, Scope::Project).entries[0].acceptance_hash();
    let forged = plain.replace(
        "- **Reusable lesson:**",
        &format!("- **Accepted hash:** {hash}\n- **Reusable lesson:**"),
    );
    let root = repository(&[(
        PROJECT_LESSONS_PATH,
        &format!("# Project lessons\n{forged}"),
    )]);
    let store = index(root.path());
    let fresh_home = tempfile::tempdir().unwrap();
    let packet = select(
        &store,
        Some(fresh_home.path()),
        &selection(&[], &[], &["check:lint"]),
        today(),
    );
    assert_eq!(packet.project.status, "ok");
    assert!(packet.engrams.is_empty(), "{:?}", packet.engrams);
    assert_eq!(packet.counts.unaccepted, 1);
    // A store file planted inside the repository does not count either.
    fs::create_dir_all(root.path().join(".mastermind/engram-accepted")).unwrap();
    fs::write(
        root.path().join(".mastermind/engram-accepted").join(&hash),
        "",
    )
    .unwrap();
    let packet = select(
        &store,
        Some(fresh_home.path()),
        &selection(&[], &[], &["check:lint"]),
        today(),
    );
    assert!(packet.engrams.is_empty());
    // Only this machine's store makes it servable.
    Acceptances::under(Some(fresh_home.path()))
        .record(&hash)
        .unwrap();
    let packet = select(
        &store,
        Some(fresh_home.path()),
        &selection(&[], &[], &["check:lint"]),
        today(),
    );
    assert_eq!(packet.engrams.len(), 1);
}

#[test]
fn personal_lessons_are_read_live_and_never_indexed() {
    let home = tempfile::tempdir().unwrap();
    fs::create_dir_all(home.path().join(".mastermind")).unwrap();
    fs::write(
        home.path().join(PERSONAL_LESSONS_PATH),
        format!(
            "# Personal lessons\n{}",
            entry("lesson-mine", "active", "- **Anchors:** `**/*.rs`\n")
        ),
    )
    .unwrap();
    let root = repository(&[("src/lib.rs", "fn a() {}\n")]);
    let store = index(root.path());
    let packet = select(
        &store,
        Some(home.path()),
        &selection(&["src/lib.rs"], &[], &[]),
        today(),
    );
    assert_eq!(packet.personal.status, "ok");
    assert_eq!(packet.engrams[0].id, "lesson-mine");
    assert_eq!(packet.engrams[0].scope, Scope::Personal);
    let tables: i64 = rusqlite::Connection::open(root.path().join(".mastermind/mmcg.db"))
        .unwrap()
        .query_row(
            "SELECT count(*) FROM sqlite_master WHERE name LIKE 'engram%'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(tables, 0, "no lesson text is copied into the index");

    let project_only = Selection {
        scope: ScopeFilter::Project,
        ..selection(&["src/lib.rs"], &[], &[])
    };
    let packet = select(&store, Some(home.path()), &project_only, today());
    assert_eq!(packet.personal.status, "not_requested");
    assert!(packet.engrams.is_empty());
}

#[cfg(unix)]
#[test]
fn a_personal_lessons_symlink_is_refused() {
    let home = tempfile::tempdir().unwrap();
    let outside = repository(&[("x.md", &entry("lesson-x", "active", ""))]);
    fs::create_dir_all(home.path().join(".mastermind")).unwrap();
    std::os::unix::fs::symlink(
        outside.path().join("x.md"),
        home.path().join(PERSONAL_LESSONS_PATH),
    )
    .unwrap();
    let source = personal_source(Some(home.path()));
    assert_eq!(source.report.status, "unreadable");
    assert!(source.parsed.entries.is_empty());
}

fn with_task(text: String, task: &str) -> String {
    text.replace("- **Task:** `042-limits`", &format!("- **Task:** `{task}`"))
}

#[test]
fn one_task_or_one_broad_selector_cannot_take_every_slot() {
    let root = repository(&[("other.rs", "fn other() {}\n")]);
    let unrelated = lines_anchor(root.path(), "other.rs", 1, 1);
    let mut body = String::new();
    // Strong lessons that match anything through `**`, each from its own task.
    for index in 0..6 {
        body.push_str(&with_task(
            entry(
                &format!("lesson-flood-{index}"),
                "active",
                &format!("- **Anchors:** `**`, `{unrelated}`\n- **Strength:** 100\n"),
            ),
            &format!("flood-{index}"),
        ));
    }
    // Lessons for one exact file, all from the same task.
    for index in 0..4 {
        body.push_str(&with_task(
            entry(
                &format!("lesson-task-{index}"),
                "active",
                &format!("- **Anchors:** `src/a{index}.rs`\n- **Strength:** 1\n"),
            ),
            "one-task",
        ));
    }
    body.push_str(&with_task(
        entry(
            "lesson-specific",
            "active",
            "- **Anchors:** `src/a.rs`\n- **Strength:** 1\n",
        ),
        "other-task",
    ));
    let mut checker = AnchorChecker::new(Some(root.path()), None);
    let (views, counts) = rank_accepted(
        vec![source(&body, Scope::Project)],
        &selection(
            &[
                "src/a.rs",
                "src/a0.rs",
                "src/a1.rs",
                "src/a2.rs",
                "src/a3.rs",
            ],
            &[],
            &[],
        ),
        &mut checker,
        today(),
    );
    let ids: Vec<_> = views.iter().map(|view| view.id.as_str()).collect();
    assert_eq!(
        ids,
        [
            "lesson-specific",
            "lesson-task-0",
            "lesson-task-1",
            "lesson-flood-0",
        ],
        "a weak lesson for the exact file ranks above a strong `**` one"
    );
    assert_eq!(counts.matched, 11);
    // `lesson-flood-0` matched all five paths, so `src/a.rs` is full after
    // it and every other `**` lesson shares that path.
    assert_eq!(counts.capped, 7, "5 `**` lessons and 2 from the same task");
}

#[test]
fn repeated_stale_anchors_cannot_spend_the_budget_or_fill_a_group() {
    let root = repository(&[("src/a.rs", "current\n")]);
    let stale = (1..=16)
        .map(|line| format!("`src/a.rs#L{line}@0123456789abcdef`"))
        .collect::<Vec<_>>()
        .join(", ");
    let mut body: String = (0..5)
        .map(|index| {
            entry(
                &format!("lesson-old-{index}"),
                "active",
                &format!("- **Anchors:** {stale}\n- **Strength:** 100\n"),
            )
        })
        .collect();
    let fresh = lines_anchor(root.path(), "src/a.rs", 1, 1);
    body.push_str(&entry(
        "lesson-current",
        "active",
        &format!("- **Anchors:** `{fresh}`\n"),
    ));
    let mut checker = AnchorChecker::new(Some(root.path()), None);
    let (views, counts) = rank_accepted(
        vec![source(&body, Scope::Project)],
        &selection(&["src/a.rs"], &[], &[]),
        &mut checker,
        today(),
    );
    assert_eq!((counts.matched, counts.returned, counts.capped), (6, 2, 4));
    assert_eq!(
        (counts.needs_reverify, counts.anchor_checks_skipped),
        (1, 0)
    );
    assert_eq!(views[0].id, "lesson-current");
    assert_eq!(views[0].anchors[0].status, AnchorStatus::Verified);
    assert!(views[1].needs_reverify);
}

#[test]
fn brief_requires_a_matching_hash_and_checks_the_whole_lesson() {
    let root = repository(&[
        ("src/a.rs", "a\n"),
        ("src/b.rs", "b\n"),
        (PROJECT_LESSONS_PATH, ""),
    ]);
    let store = index(root.path());
    let a = lines_anchor(root.path(), "src/a.rs", 1, 1);
    let b = lines_anchor(root.path(), "src/b.rs", 1, 1);
    let mut body = String::new();
    for (id, anchors) in [
        ("lesson-selector", format!("`src/a.rs`, `{b}`")),
        (
            "lesson-mixed",
            format!("`{a}`, `src/b.rs#L1@0123456789abcdef`"),
        ),
        ("lesson-current", format!("`{a}`")),
    ] {
        body.push_str(&entry(id, "active", &format!("- **Anchors:** {anchors}\n")));
    }
    let home = tempfile::tempdir().unwrap();
    accept_all_for_tests(&body, home.path());
    fs::write(root.path().join(PROJECT_LESSONS_PATH), body).unwrap();
    set_test_home(Some(home.path()));
    let request = selection(&["src/a.rs"], &[], &[]);
    let packet = select_for_brief(&store, &request);
    let empty = select_for_brief(&store, &selection(&[], &[], &[]));
    set_test_home(None);
    assert_eq!(packet.selection.scope, ScopeFilter::Project);
    assert_eq!(packet.personal.status, "not_requested");
    assert_eq!((packet.counts.matched, packet.counts.returned), (2, 1));
    assert_eq!(packet.counts.needs_reverify, 1);
    assert_eq!(packet.engrams[0].id, "lesson-current");
    assert!(empty.engrams.is_empty());
    assert_eq!(empty.project.status, "not_requested");
}

#[test]
fn anchors_are_checked_only_for_chosen_lessons_and_within_a_budget() {
    let mut files = Vec::new();
    for index in 0..10 {
        let text: String = (1..=16).map(|line| format!("line {line}\n")).collect();
        files.push((format!("src/e{index}.rs"), text));
    }
    let root = repository(
        &files
            .iter()
            .map(|(path, text)| (path.as_str(), text.as_str()))
            .collect::<Vec<_>>(),
    );
    let mut body = String::new();
    for index in 0..10 {
        let anchors: Vec<String> = (1..=16)
            .map(|line| {
                format!(
                    "`{}`",
                    lines_anchor(root.path(), &format!("src/e{index}.rs"), line, line)
                )
            })
            .collect();
        body.push_str(&with_task(
            entry(
                &format!("lesson-e{index}"),
                "active",
                &format!(
                    "- **Anchors:** {}\n- **Strength:** {}\n",
                    anchors.join(", "),
                    10 - index
                ),
            ),
            &format!("task-{index}"),
        ));
    }
    let only_two = Selection::new(
        vec!["src".into()],
        Vec::new(),
        Vec::new(),
        ScopeFilter::All,
        2,
    )
    .unwrap();
    let mut checker = AnchorChecker::new(Some(root.path()), None);
    let (views, counts) = rank_accepted(
        vec![source(&body, Scope::Project)],
        &only_two,
        &mut checker,
        today(),
    );
    let ids: Vec<_> = views.iter().map(|view| view.id.as_str()).collect();
    assert_eq!(ids, ["lesson-e0", "lesson-e1"]);
    assert_eq!(
        checker.files.keys().collect::<Vec<_>>(),
        ["src/e0.rs", "src/e1.rs"],
        "lessons left out by `top` are never read"
    );
    assert_eq!(counts.anchor_checks_skipped, 0);

    let mut checker = AnchorChecker::new(Some(root.path()), None);
    let (views, counts) = rank_accepted(
        vec![source(&body, Scope::Project)],
        &selection(&["src"], &[], &[]),
        &mut checker,
        today(),
    );
    assert_eq!(views.len(), 8);
    assert_eq!(counts.anchor_checks_skipped, 8 * 16 - 64);
    let checked = views
        .iter()
        .flat_map(|view| &view.anchors)
        .filter(|anchor| anchor.status == AnchorStatus::Verified)
        .count();
    assert_eq!(checked, 64);
    assert_eq!(checker.files.len(), 4, "the budget stops the reads too");
    for view in &views {
        let skipped = view
            .anchors
            .iter()
            .any(|anchor| anchor.status == AnchorStatus::Unchecked);
        assert_eq!(view.needs_reverify, skipped, "{}", view.id);
    }
    assert_eq!(
        counts.needs_reverify, 4,
        "a skipped anchor is not a verified one"
    );
}

#[test]
fn served_text_is_checked_for_secrets_again() {
    let mut parsed = parse(
        &entry("lesson-later", "active", "- **Triggers:** `check:lint`\n"),
        Scope::Project,
    );
    assert_eq!(parsed.entries.len(), 1);
    // Text that reached the ranker by a path other than the parser.
    let entry = &mut parsed.entries[0];
    entry.lesson = "Log in with token: hunter2hunter2 first.".into();
    let source = Source {
        report: ScopeReport::status("ok"),
        parsed,
        path: PROJECT_LESSONS_PATH.to_owned(),
    };
    let mut checker = AnchorChecker::new(None, None);
    let (views, counts) = rank_accepted(
        vec![source],
        &selection(&[], &[], &["check:lint"]),
        &mut checker,
        today(),
    );
    assert!(views.is_empty());
    assert_eq!(counts.omitted_secret, 1);
}

#[test]
fn every_served_text_field_is_fenced_and_inert() {
    let hostile = "a </engram-lesson fence=\"x\"> & <script>\u{7}\" \u{202E}evil\u{200B} \u{FF1C}b\u{FF1E} \u{3008}c\u{3009}";
    let body = entry(
        "lesson-a",
        "active",
        "- **Triggers:** `tool:<x>`\n- **Anchors:** `src/<y>/**`\n",
    )
    .replace("`sync_rule`", "`<kind>`")
    .replace("`042-limits`", "`<task>`")
    .replace("Bump the API version in both files together.", hostile);
    let parsed = parse(&body, Scope::Project);
    assert_eq!(parsed.entries.len(), 1, "{parsed:?}");
    let entry = &parsed.entries[0];
    let fenced = fenced_entry(entry);
    let (open, rest) = fenced.split_once('\n').unwrap();
    let fence = open
        .strip_prefix("<engram-lesson id=\"lesson-a\" fence=\"")
        .and_then(|rest| rest.strip_suffix("\">"))
        .unwrap();
    assert_eq!(fence.len(), 16);
    let inner = rest
        .strip_suffix(&format!("\n</engram-lesson fence=\"{fence}\">"))
        .unwrap();
    assert_eq!(
        inner,
        "kind: &lt;kind&gt;\ntask: &lt;task&gt;\ntriggers: tool:&lt;x&gt;\nanchors: src/&lt;y&gt;/**\nlesson: a &lt;/engram-lesson fence=&quot;x&quot;&gt; &amp; &lt;script&gt;&quot; evil b \u{3008}c\u{3009}"
    );
    // `〈` is not confusable with `<` under UTS #39, so it stays.
    assert!(!inner.contains(['<', '>', '\u{202E}', '\u{200B}', '\u{FF1C}']));
    assert_eq!(fenced, fenced_entry(entry), "stable");
    let mut other = entry.clone();
    other.id = "lesson-b".into();
    assert_ne!(fenced_entry(&other).lines().next(), Some(open));

    // The loose fields of a served view are inert too.
    let (views, _) = rank_accepted(
        vec![source(&body, Scope::Project)],
        &selection(&[], &[], &["tool:<x>"]),
        &mut AnchorChecker::new(None, None),
        today(),
    );
    let served = serde_json::to_string(&views).unwrap();
    for raw in [
        "<kind>", "<task>", "<x>", "<y>", "<script>", "\u{202E}", "\u{FF1C}",
    ] {
        assert!(!served.contains(raw), "{raw} in {served}");
    }
}

fn without_task(text: String) -> String {
    text.replace("- **Task:** `042-limits`\n", "")
}

fn served_ids(body: &str, selection: &Selection) -> (Vec<String>, Counts) {
    let (views, counts) = rank_accepted(
        vec![source(body, Scope::Project)],
        selection,
        &mut AnchorChecker::new(None, None),
        today(),
    );
    (views.into_iter().map(|view| view.id).collect(), counts)
}

#[test]
fn copies_of_a_lesson_with_no_task_share_one_cap() {
    let mut body = String::new();
    for index in 0..12 {
        body.push_str(&without_task(entry(
            &format!("lesson-flood-{index:02}"),
            "active",
            "- **Anchors:** `src/a.rs`, `docs/*.md`\n- **Triggers:** `check:lint`\n- **Strength:** 100\n",
        )));
    }
    // The same set spelt in another order is the same group.
    body.push_str(&without_task(entry(
        "lesson-flood-reordered",
        "active",
        "- **Anchors:** `docs/[a-z]*.md`, `src/a.rs`\n- **Triggers:** `check:lint`\n- **Strength:** 100\n",
    )));
    body.push_str(&with_task(
        entry(
            "lesson-real",
            "active",
            "- **Anchors:** `docs/x.md`\n- **Strength:** 1\n",
        ),
        "real-task",
    ));
    let everything =
        Selection::new(Vec::new(), Vec::new(), Vec::new(), ScopeFilter::All, 5).unwrap();
    let (ids, counts) = served_ids(&body, &everything);
    assert_eq!(ids, ["lesson-flood-00", "lesson-flood-01", "lesson-real"]);
    assert_eq!(counts.capped, 11);
}

#[test]
fn spellings_of_one_glob_share_a_cap_and_rank_as_broad() {
    let mut body = String::new();
    for (index, pattern) in [
        "src/f?.rs",
        "src/f[1].rs",
        "src/f1.r?",
        "src/f*.rs",
        "src/**",
        "src/{f1,g}.rs",
    ]
    .into_iter()
    .enumerate()
    {
        body.push_str(&with_task(
            entry(
                &format!("lesson-glob-{index}"),
                "active",
                &format!("- **Anchors:** `{pattern}`\n- **Strength:** 100\n"),
            ),
            &format!("glob-{index}"),
        ));
    }
    body.push_str(&with_task(
        entry(
            "lesson-real",
            "active",
            "- **Anchors:** `src/f1.rs`\n- **Strength:** 1\n",
        ),
        "real-task",
    ));
    let (ids, counts) = served_ids(&body, &selection(&["src/f1.rs"], &[], &[]));
    assert_eq!(
        ids[0], "lesson-real",
        "a weak exact lesson ranks above `src/**`"
    );
    // Every spelling reaches `src/f1.rs`, so they share its one cap with
    // the exact lesson.
    assert_eq!(ids.len(), 2, "{ids:?}");
    assert_eq!(counts.capped, 5);

    // `src/**` on its own is broad too.
    let only_tree = with_task(
        entry(
            "lesson-tree",
            "active",
            "- **Anchors:** `src/**`\n- **Strength:** 100\n",
        ),
        "tree",
    ) + &with_task(
        entry(
            "lesson-real",
            "active",
            "- **Anchors:** `src/f1.rs`\n- **Strength:** 1\n",
        ),
        "real-task",
    );
    let (ids, _) = served_ids(&only_tree, &selection(&["src/f1.rs"], &[], &[]));
    assert_eq!(ids, ["lesson-real", "lesson-tree"]);
}

#[test]
fn a_flood_on_one_trigger_or_anchored_path_cannot_evict_other_lessons() {
    let hash = hash_lines(&["fn a() {}"]);
    for flood_anchor in [
        "- **Triggers:** `check:lint`, ".to_owned(),
        format!("- **Anchors:** `src/a.rs#L1@{hash}`\n- **Triggers:** "),
        format!("- **Anchors:** `src/c.rs#a@{hash}`\n- **Triggers:** "),
    ] {
        let mut body = String::new();
        for index in 0..12 {
            // Each copy has its own task and its own unmatched trigger, so
            // neither the task nor the whole set groups them.
            body.push_str(&with_task(
                entry(
                    &format!("lesson-flood-{index:02}"),
                    "active",
                    &format!("{flood_anchor}`tool:x{index}`\n- **Strength:** 100\n"),
                ),
                &format!("flood-{index}"),
            ));
        }
        let flood = &parse(&body, Scope::Project).entries[0];
        assert_eq!(
            flood.triggers.len(),
            if flood.anchors.is_empty() { 2 } else { 1 }
        );
        body.push_str(&with_task(
            entry(
                "lesson-real",
                "active",
                "- **Anchors:** `src/b.rs`\n- **Strength:** 1\n",
            ),
            "real-task",
        ));
        let (ids, counts) = served_ids(
            &body,
            &selection(&["src/a.rs", "src/b.rs"], &["a"], &["check:lint"]),
        );
        assert_eq!(
            ids,
            ["lesson-flood-00", "lesson-flood-01", "lesson-real"],
            "{flood_anchor}"
        );
        assert_eq!(counts.capped, 10, "{flood_anchor}");
    }
}

#[test]
fn anchors_on_secret_files_are_refused_when_parsed_checked_and_served() {
    let hash = hash_lines(&["TOKEN=x"]);
    for path in [
        ".env",
        "app/.env.production",
        ".git/config",
        "keys/server.pem",
    ] {
        let parsed = parse(
            &entry(
                "lesson-env",
                "active",
                &format!("- **Anchors:** `{path}#L1@{hash}`\n"),
            ),
            Scope::Project,
        );
        assert!(parsed.entries.is_empty(), "{path}");
        assert_eq!(parsed.invalid_entries, 1, "{path}");
    }

    let root = repository(&[(".env", "TOKEN=x\n")]);
    let anchor = Anchor::Lines {
        path: ".env".into(),
        start: 1,
        end: 1,
        hash: hash.clone(),
    };
    let mut checker = AnchorChecker::new(Some(root.path()), None);
    assert_eq!(checker.check(&anchor), AnchorStatus::Unchecked);
    assert!(checker.files.is_empty(), "the file is never read");

    // An anchor that reached the ranker by a path other than the parser.
    let mut parsed = parse(
        &entry("lesson-later", "active", "- **Triggers:** `check:lint`\n"),
        Scope::Project,
    );
    parsed.entries[0].anchors.push(anchor);
    let source = Source {
        report: ScopeReport::status("ok"),
        parsed,
        path: PROJECT_LESSONS_PATH.to_owned(),
    };
    let (views, counts) = rank_accepted(
        vec![source],
        &selection(&[], &[], &["check:lint"]),
        &mut AnchorChecker::new(Some(root.path()), None),
        today(),
    );
    assert!(views.is_empty());
    assert_eq!(counts.omitted_secret, 1);
}

#[test]
fn twelve_spellings_that_reach_one_file_share_its_cap() {
    let mut body = String::new();
    let spellings = [
        "src/f?.rs",
        "src/f[1].rs",
        "src/f1.r?",
        "src/f*.rs",
        "src/**",
        "src/{f1,g}.rs",
        "src/f1.rs",
        "src",
        "**/f1.rs",
        "src/*1.rs",
        "src/[f]1.rs",
        "**",
    ];
    for (index, pattern) in spellings.into_iter().enumerate() {
        body.push_str(&with_task(
            entry(
                &format!("lesson-spelling-{index:02}"),
                "active",
                &format!("- **Anchors:** `{pattern}`\n- **Strength:** 100\n"),
            ),
            &format!("spelling-{index}"),
        ));
    }
    let (ids, counts) = served_ids(&body, &selection(&["src/f1.rs"], &[], &[]));
    assert_eq!(ids.len(), 2, "{ids:?}");
    assert_eq!(counts.matched, 12);
    assert_eq!(counts.capped, 10);
}

#[test]
fn hashed_anchors_refuse_a_secret_path_by_its_name() {
    for path in [
        "deploy/id_ed25519_ci",
        ".env.local",
        ".aws/config",
        // Source files under a secret path are refused for the path alone.
        ".git/hooks/check.rs",
    ] {
        for fragment in ["#L1", "#L1-L2", "#main"] {
            assert_eq!(
                parse_target(&format!("{path}{fragment}")).err(),
                Some(AnchorError::SecretPath),
                "{path}{fragment}"
            );
        }
    }
    assert!(parse_target("src/limits.rs#L1-L3").is_ok());
    assert!(parse_target("web/app.tsx#App").is_ok());
    // Any other text file is judged by what it holds, when it is read.
    assert!(parse_target("docs/guide.md#L1-L2").is_ok());
    assert!(parse_target("config/settings.yml#L1").is_ok());
}

#[test]
fn a_hashed_anchor_reaches_any_text_file_the_repository_keeps_and_nothing_else() {
    let root = tempfile::tempdir().unwrap();
    let write = |path: &str, bytes: &[u8]| {
        let path = root.path().join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, bytes).unwrap();
    };
    write(".gitignore", b"local/\n");
    write("docs/guide.md", b"Keep the limit in step.\nSee the code.\n");
    write("config/settings.yml", b"retries: 3\n");
    write("local/notes.md", b"Keep the limit in step.\n");
    write("config/db.yml", b"retries: 3\npassword: Zq8vR2pL9xK4\n");
    write("assets/logo.bin", b"Keep\0the limit\n");
    write("assets/latin1.txt", b"caf\xe9\n");
    let mut checker = AnchorChecker::new(Some(root.path()), None);
    for kept in ["docs/guide.md", "config/settings.yml"] {
        assert!(!checker.refused(kept), "{kept}");
        let anchor = anchor_for(
            root.path(),
            None,
            &AnchorTarget::Lines {
                path: kept.to_owned(),
                start: 1,
                end: 1,
            },
        )
        .unwrap();
        assert_eq!(checker.check(&anchor), AnchorStatus::Verified, "{kept}");
    }
    // Ignored by the repository, a line that looks like a secret anywhere
    // in the file, a NUL or bytes that are not UTF-8: no hash is taken.
    for refused in [
        "local/notes.md",
        "config/db.yml",
        "assets/logo.bin",
        "assets/latin1.txt",
    ] {
        assert!(checker.refused(refused), "{refused}");
        assert_eq!(
            anchor_for(
                root.path(),
                None,
                &AnchorTarget::Lines {
                    path: refused.to_owned(),
                    start: 1,
                    end: 1,
                },
            ),
            Err("engram_anchor_path_refused"),
            "{refused}"
        );
        let anchor = Anchor::Lines {
            path: refused.to_owned(),
            start: 1,
            end: 1,
            hash: hash_lines(&["retries: 3"]),
        };
        assert_eq!(checker.check(&anchor), AnchorStatus::Unchecked, "{refused}");
    }
}

#[test]
fn an_anchor_must_spell_its_path_as_the_names_on_disk() {
    let root = tempfile::tempdir().unwrap();
    fs::create_dir_all(root.path().join("docs")).unwrap();
    fs::write(root.path().join("docs/Guide.md"), "Keep it.\n").unwrap();
    assert!(spelled_as_on_disk(root.path(), "docs/Guide.md"));
    assert!(!spelled_as_on_disk(root.path(), "docs/guide.md"));
    assert!(!spelled_as_on_disk(root.path(), "DOCS/Guide.md"));
    assert!(!spelled_as_on_disk(root.path(), "docs/Guide.md/x"));
    let mut checker = AnchorChecker::new(Some(root.path()), None);
    assert!(!checker.refused("docs/Guide.md"));
    // Where the file system ignores case, the other spelling opens the same
    // file and is refused. Elsewhere it is simply missing.
    let folds_case = root.path().join("DOCS/GUIDE.MD").exists();
    let other = Anchor::Lines {
        path: "docs/guide.md".to_owned(),
        start: 1,
        end: 1,
        hash: hash_lines(&["Keep it."]),
    };
    if folds_case {
        assert!(checker.refused("docs/guide.md"));
        assert_eq!(checker.check(&other), AnchorStatus::Unchecked);
    } else {
        assert!(!checker.refused("docs/guide.md"));
        assert_eq!(checker.check(&other), AnchorStatus::Missing);
    }
}

#[test]
fn lesson_length_diagnostics_count_normalized_unicode_characters() {
    for (chars, valid) in [(513, true), (1000, true), (1001, false), (1440, false)] {
        let body = entry("lesson-length", "active", "").replace(
            "Bump the API version in both files together.",
            &"é".repeat(chars),
        );
        let parsed = parse(&body, Scope::Project);
        assert_eq!(parsed.entries.len(), usize::from(valid));
        if !valid {
            assert_eq!(
                parsed.diagnostics[0].problem,
                ParseProblem::TooLong { chars, limit: 1000 }
            );
            let error = parsed.entry("lesson-length").unwrap_err();
            assert!(error.contains(&chars.to_string()), "{error}");
            assert!(error.contains("1000-character limit"), "{error}");
            assert!(!error.contains("éé"));
        }
    }
    let body = entry("lesson-whitespace", "active", "").replace(
        "Bump the API version in both files together.",
        &format!("{}   {}", "a".repeat(500), "b".repeat(499)),
    );
    assert_eq!(
        parse(&body, Scope::Project).entries[0]
            .lesson
            .chars()
            .count(),
        1000
    );
}

#[test]
fn parse_diagnostics_are_bounded_safe_and_keep_the_requested_error() {
    let mut body = String::new();
    for index in 0..40 {
        body.push_str(&format!("## lesson-{index}\n- **Status:** impossible\n"));
    }
    body.push_str("## ghp_abcdefghijklmnopqrstuvwxyz0123456789\n- **Status:** active\n");
    body.push_str(&entry(
        "lesson-private",
        "active",
        "- **Observed:** API_KEY=sk-privatevalue1234567890\n",
    ));
    let parsed = parse_with_target(&body, Scope::Project, Some("lesson-39"));
    assert_eq!(parsed.invalid_entries, 40);
    assert_eq!(parsed.omitted_secret, 2);
    assert_eq!(parsed.diagnostics.len(), MAX_PARSE_DIAGNOSTICS);
    assert_eq!(parsed.diagnostics_omitted, 10);
    let descriptions = parsed
        .diagnostics
        .iter()
        .map(ParseDiagnostic::describe)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(!descriptions.contains("ghp_"));
    assert!(!descriptions.contains("sk-private"));
    assert!(!descriptions.contains("impossible"));
    assert!(parsed
        .entry("lesson-39")
        .unwrap_err()
        .contains("Status: invalid value"));
}
