//! CLI index commands outside a Git work tree answer `not_a_repository`.

use std::process::Command;

fn mmcg() -> Command {
    Command::new(env!("CARGO_BIN_EXE_mmcg"))
}

fn folder_outside_git() -> tempfile::TempDir {
    let root = tempfile::Builder::new()
        .prefix("cli-nongit-")
        .tempdir()
        .unwrap();
    let outside_git = Command::new("git")
        .args(["rev-parse", "--is-inside-work-tree"])
        .current_dir(root.path())
        .output()
        .unwrap();
    assert!(
        !outside_git.status.success(),
        "the fixture must not be in Git"
    );
    root
}

fn assert_not_a_repository(output: &std::process::Output, leftover: Option<&std::path::Path>) {
    assert!(
        !output.status.success(),
        "stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stderr.contains("not_a_repository") || stdout.contains("not_a_repository"),
        "stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        !stderr.contains("index_stale") && !stdout.contains("index_stale"),
        "stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        !stderr.contains("open index parent") && !stdout.contains("open index parent"),
        "stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    if let Some(path) = leftover {
        assert!(path.is_file(), "the leftover index must stay as it is");
    }
}

#[test]
fn status_query_and_concept_outside_git_are_not_a_repository() {
    let root = folder_outside_git();
    for args in [
        vec!["status".to_string(), root.path().display().to_string()],
        vec!["query".into(), "search".into(), "hello".into()],
        vec!["concept".into(), "hello".into()],
    ] {
        let output = mmcg()
            .args(&args)
            .current_dir(root.path())
            .output()
            .unwrap();
        assert_not_a_repository(&output, None);
        assert!(!root.path().join(".mastermind").exists());
    }
}

#[test]
fn status_outside_git_does_not_report_counts_from_a_foreign_leftover() {
    let root = folder_outside_git();
    let unrelated = tempfile::tempdir().unwrap();
    let state = root.path().join(".mastermind");
    std::fs::create_dir(&state).unwrap();
    let db = state.join("mmcg.db");
    let status = Command::new("git")
        .args(["init", "-q"])
        .current_dir(unrelated.path())
        .status()
        .unwrap();
    assert!(status.success());
    // Plant a current leftover that records another root, using the library
    // would pull the whole crate into this integration test. Write a small
    // schema-compatible file with rustc? Too heavy. Create it with `mmcg
    // --index` from a git repo and copy the file? `index` works outside git.
    let plant = mmcg()
        .args(["index", unrelated.path().to_str().unwrap()])
        .current_dir(unrelated.path())
        .output()
        .unwrap();
    assert!(
        plant.status.success(),
        "stderr:\n{}",
        String::from_utf8_lossy(&plant.stderr)
    );
    let planted = unrelated.path().join(".mastermind/mmcg.db");
    assert!(planted.is_file());
    std::fs::copy(&planted, &db).unwrap();

    let output = mmcg()
        .args(["status", root.path().to_str().unwrap()])
        .current_dir(root.path())
        .output()
        .unwrap();
    assert_not_a_repository(&output, Some(&db));
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        !text.contains(" files") && !text.contains("0 files"),
        "{text}"
    );
}
