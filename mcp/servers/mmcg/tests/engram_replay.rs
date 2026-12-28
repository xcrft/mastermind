use mmcg::engram::review::{describe, review, Action, Reviewer};
use mmcg::engram::{
    anchor_for, parse_target, select, AnchorStatus, ScopeFilter, Selection, PROJECT_LESSONS_PATH,
};
use mmcg::indexer::Indexer;
use mmcg::store::Store;
use std::fs;

#[test]
fn current_lessons_survive_top_and_file_limits_after_each_line_mutation() {
    let repo = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let root = repo.path();
    let source = root.join("retry.py");
    fs::write(&source, "a = 1\nb = 2\nc = 3\n").unwrap();
    let lessons = root.join(PROJECT_LESSONS_PATH);
    fs::create_dir_all(lessons.parent().unwrap()).unwrap();
    let mut body = String::new();
    for (name, line, strength) in [("a", 1, 3), ("b", 2, 2), ("c", 3, 1)] {
        let target = parse_target(&format!("retry.py#L{line}")).unwrap();
        let anchor = anchor_for(root, None, &target).unwrap().render();
        body.push_str(&format!(
            "\n## lesson-{name}\n\n- **Status:** candidate\n- **Kind:** `gotcha`\n\
             - **Task:** `test-{name}`\n- **Strength:** {strength}\n- **Anchors:** `{anchor}`\n\
             - **Reusable lesson:** Synthetic rule {name} about retry delays.\n"
        ));
    }
    fs::write(lessons, body).unwrap();
    let today = 20_000;
    let date = mmcg::lessons::ymd_from_unix(today as u64 * 86_400);
    for id in ["lesson-a", "lesson-b", "lesson-c"] {
        let reviewer = Reviewer {
            name: "Synthetic fixture",
            today: &date,
            expected: Some(&describe(root, id).unwrap()),
        };
        assert!(
            review(root, None, Some(home.path()), id, Action::Accept, &reviewer)
                .unwrap()
                .served
        );
    }

    let mut store = Store::open(root.join(".mastermind/mmcg.db")).unwrap();
    Indexer::new(root).index_all(&mut store, true).unwrap();
    let cases: [([u8; 3], &[&str]); 8] = [
        ([1, 2, 3], &["lesson-a", "lesson-b"]),
        ([1, 2, 0], &["lesson-a", "lesson-b"]),
        ([1, 0, 3], &["lesson-a", "lesson-c"]),
        ([1, 0, 0], &["lesson-a"]),
        ([0, 2, 3], &["lesson-b", "lesson-c"]),
        ([0, 2, 0], &["lesson-b"]),
        ([0, 0, 3], &["lesson-c"]),
        ([0, 0, 0], &[]),
    ];
    for ([a, b, c], expected) in cases {
        fs::write(&source, format!("a = {a}\nb = {b}\nc = {c}\n")).unwrap();
        for top in [1, 8] {
            let selection = Selection::new(
                vec!["retry.py".into()],
                vec![],
                vec![],
                ScopeFilter::Project,
                top,
            )
            .unwrap();
            let packet = select(&store, Some(home.path()), &selection, today);
            let label = format!("values=[{a}, {b}, {c}] top={top}");
            assert_eq!(packet.counts.matched, 3, "{label}");
            assert_eq!(
                packet.engrams.len(),
                if top == 1 { 1 } else { 2 },
                "{label}"
            );
            for (position, entry) in packet.engrams.iter().enumerate() {
                let status = entry.anchors[0].status;
                if let Some(id) = expected.get(position) {
                    assert_eq!(entry.id, *id, "{label}");
                    assert!(!entry.needs_reverify, "{label}");
                    assert_eq!(status, AnchorStatus::Verified, "{label}");
                } else {
                    assert!(entry.needs_reverify, "{label}");
                    assert_eq!(status, AnchorStatus::Changed, "{label}");
                }
            }
        }
    }
}
