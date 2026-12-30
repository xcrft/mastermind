//! Default-index CLI commands outside a Git work tree answer `not_a_repository`.
//! `doctor` and `engram` still run in that folder.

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
    copy_index(&planted, &db);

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

fn plant_indexed_repo() -> (tempfile::TempDir, std::path::PathBuf) {
    let repo = tempfile::Builder::new()
        .prefix("cli-plant-")
        .tempdir()
        .unwrap();
    assert!(Command::new("git")
        .args(["init", "-q"])
        .current_dir(repo.path())
        .status()
        .unwrap()
        .success());
    std::fs::create_dir_all(repo.path().join("src")).unwrap();
    std::fs::write(repo.path().join("src/lib.rs"), "pub fn planted() {}\n").unwrap();
    let plant = mmcg()
        .args(["index", "."])
        .current_dir(repo.path())
        .output()
        .unwrap();
    assert!(
        plant.status.success(),
        "stderr:\n{}",
        String::from_utf8_lossy(&plant.stderr)
    );
    let db = repo.path().join(".mastermind/mmcg.db");
    assert!(db.is_file());
    compact_index(&db);
    (repo, db)
}

fn copy_index(src: &std::path::Path, dest: &std::path::Path) {
    std::fs::copy(src, dest).unwrap();
    for suffix in ["-wal", "-shm"] {
        let from = {
            let mut path = src.as_os_str().to_os_string();
            path.push(suffix);
            std::path::PathBuf::from(path)
        };
        if from.is_file() {
            let mut to = dest.as_os_str().to_os_string();
            to.push(suffix);
            std::fs::copy(&from, to).unwrap();
        }
    }
}

fn compact_index(db: &std::path::Path) {
    rewrite_index_without_sidecars(db, false);
}

fn sidecar(db: &std::path::Path, suffix: &str) -> std::path::PathBuf {
    let mut path = db.as_os_str().to_os_string();
    path.push(suffix);
    std::path::PathBuf::from(path)
}

/// Rebuild `db` as a sidecar-free DELETE-mode file by vacuuming a private
/// copy. The original path is never opened, so this cannot leave `-wal` or
/// `-shm` beside it, including when the source is still in WAL mode.
fn rewrite_index_without_sidecars(db: &std::path::Path, drop_root: bool) {
    let py = db.parent().unwrap().join("rewrite_index.py");
    std::fs::write(
        &py,
        r#"
import os, shutil, sqlite3, sys, tempfile

src = sys.argv[1]
drop_root = sys.argv[2] == "drop-root"
work = tempfile.mkdtemp(prefix="rewrite-index-")
name = os.path.basename(src)
copy = os.path.join(work, name)
shutil.copyfile(src, copy)
wal = src + "-wal"
if os.path.isfile(wal):
    shutil.copyfile(wal, copy + "-wal")
vacuumed = os.path.join(work, name + ".vacuum")
connection = sqlite3.connect(copy)
connection.execute("VACUUM INTO '{0}'".format(vacuumed.replace("'", "''")))
connection.close()
if drop_root:
    cleaned = sqlite3.connect(vacuumed)
    cleaned.execute("DELETE FROM meta WHERE key = 'index_root'")
    cleaned.commit()
    cleaned.close()
os.replace(vacuumed, src)
for suffix in ("-wal", "-shm", "-journal"):
    sidecar = src + suffix
    if os.path.lexists(sidecar):
        os.remove(sidecar)
shutil.rmtree(work)
"#,
    )
    .unwrap();
    let mode = if drop_root { "drop-root" } else { "keep-root" };
    let out = Command::new("python3")
        .args([py.to_str().unwrap(), db.to_str().unwrap(), mode])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let _ = std::fs::remove_file(py);
    assert!(
        !sidecar(db, "-wal").exists() && !sidecar(db, "-shm").exists(),
        "rewrite must not leave journal sidecars beside the leftover"
    );
}

fn drop_index_root(db: &std::path::Path) {
    rewrite_index_without_sidecars(db, true);
}

fn output_text(output: &std::process::Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

#[test]
fn map_outside_git_does_not_print_a_foreign_leftover_map() {
    let root = folder_outside_git();
    let (_repo, planted) = plant_indexed_repo();
    let state = root.path().join(".mastermind");
    std::fs::create_dir(&state).unwrap();
    let db = state.join("mmcg.db");
    copy_index(&planted, &db);

    let output = mmcg().arg("map").current_dir(root.path()).output().unwrap();
    assert_not_a_repository(&output, Some(&db));
    let text = output_text(&output);
    assert!(text.contains("outside a Git work tree"), "{text}");
    assert!(
        !text.contains("planted") && !text.contains("src/lib.rs"),
        "foreign map data leaked:\n{text}"
    );
}

#[test]
fn doctor_outside_git_still_reports_and_does_not_print_a_foreign_map() {
    let root = folder_outside_git();
    let (_repo, planted) = plant_indexed_repo();
    let state = root.path().join(".mastermind");
    std::fs::create_dir(&state).unwrap();
    let db = state.join("mmcg.db");
    copy_index(&planted, &db);

    let scratch = tempfile::tempdir().unwrap();
    let output = mmcg()
        .env("TMPDIR", scratch.path())
        .env("TMP", scratch.path())
        .env("TEMP", scratch.path())
        .args(["doctor", "--json"])
        .current_dir(root.path())
        .output()
        .unwrap();
    let text = output_text(&output);
    assert!(
        !text.contains("not_a_repository") && !text.contains("outside a Git work tree"),
        "doctor must not abort at the git gate:\n{text}"
    );
    let report: serde_json::Value =
        serde_json::from_slice(&output.stdout).unwrap_or_else(|error| panic!("{error}: {text}"));
    let checks = report["checks"]
        .as_array()
        .unwrap_or_else(|| panic!("missing checks: {text}"));
    assert!(!checks.is_empty(), "{text}");
    assert_eq!(output.status.code(), Some(1), "{text}");
    assert!(
        checks
            .iter()
            .any(|check| check["name"] == "MCP handshake" && check["status"] == "ok"),
        "{text}"
    );
    assert!(
        scratch.path().read_dir().unwrap().next().is_none(),
        "doctor left temporary files"
    );
    assert!(
        !text.contains("planted") && !text.contains("src/lib.rs"),
        "foreign map data leaked:\n{text}"
    );
    assert!(db.is_file(), "the leftover index must stay as it is");
}

#[test]
fn engram_outside_git_still_runs_and_does_not_print_a_foreign_map() {
    let root = folder_outside_git();
    let (_repo, planted) = plant_indexed_repo();
    let state = root.path().join(".mastermind");
    std::fs::create_dir(&state).unwrap();
    let db = state.join("mmcg.db");
    copy_index(&planted, &db);
    std::fs::create_dir_all(state.join("tasks")).unwrap();
    const ID: &str = "lesson-aaaaaaaaaaaaaaaa";
    std::fs::write(
        state.join("tasks/_lessons.md"),
        format!(
            "# Project lessons\n\n## {ID}\n\n- **Status:** candidate\n- **Kind:** `gotcha`\n- **Reusable lesson:** Keep the gate tight.\n"
        ),
    )
    .unwrap();
    let home = root.path().join("home");
    std::fs::create_dir(&home).unwrap();

    let output = mmcg()
        .args(["engram", "reject", ID, "--root"])
        .arg(root.path())
        .current_dir(root.path())
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .output()
        .unwrap();
    let text = output_text(&output);
    assert!(
        output.status.success(),
        "engram must still run outside a work tree:\n{text}"
    );
    assert!(
        !text.contains("not_a_repository") && !text.contains("outside a Git work tree"),
        "engram must not abort at the git gate:\n{text}"
    );
    assert!(
        !text.contains("planted") && !text.contains("src/lib.rs"),
        "foreign map data leaked:\n{text}"
    );
    assert!(db.is_file(), "the leftover index must stay as it is");
    let lessons = std::fs::read_to_string(state.join("tasks/_lessons.md")).unwrap();
    assert!(lessons.contains("- **Status:** resolved"), "{lessons}");
}

#[test]
fn git_unavailable_is_distinct_from_outside_a_work_tree() {
    let root = folder_outside_git();
    let empty_path = root.path().join("empty-bin");
    std::fs::create_dir(&empty_path).unwrap();
    let output = mmcg()
        .args(["status", root.path().to_str().unwrap()])
        .current_dir(root.path())
        .env("PATH", &empty_path)
        .output()
        .unwrap();
    assert!(
        !output.status.success(),
        "stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let text = output_text(&output);
    assert!(
        text.contains("git_unavailable") || text.contains("git unavailable"),
        "{text}"
    );
    assert!(!text.contains("outside a Git work tree"), "{text}");
    assert!(!root.path().join(".mastermind").exists());
}

#[test]
fn unrooted_leftover_inside_git_uses_the_leftover_message() {
    let root = tempfile::Builder::new()
        .prefix("cli-unrooted-")
        .tempdir()
        .unwrap();
    assert!(Command::new("git")
        .args(["init", "-q"])
        .current_dir(root.path())
        .status()
        .unwrap()
        .success());
    let (_repo, planted) = plant_indexed_repo();
    let state = root.path().join(".mastermind");
    std::fs::create_dir(&state).unwrap();
    let db = state.join("mmcg.db");
    copy_index(&planted, &db);
    drop_index_root(&db);
    let before = std::fs::read(&db).unwrap();

    let output = mmcg()
        .args(["status", root.path().to_str().unwrap()])
        .current_dir(root.path())
        .output()
        .unwrap();
    assert!(
        !output.status.success(),
        "stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let text = output_text(&output);
    assert!(
        text.contains("leftover index has data but no root"),
        "{text}"
    );
    assert!(!text.contains("outside a Git work tree"), "{text}");
    assert!(!text.contains("planted"), "{text}");
    assert_eq!(std::fs::read(&db).unwrap(), before);
    assert!(!root.path().join(".mastermind/mmcg.db-wal").exists());
    assert!(!root.path().join(".mastermind/mmcg.db-shm").exists());
}

#[test]
fn other_root_leftover_inside_git_is_index_stale_without_foreign_data() {
    let root = tempfile::Builder::new()
        .prefix("cli-other-root-")
        .tempdir()
        .unwrap();
    assert!(Command::new("git")
        .args(["init", "-q"])
        .current_dir(root.path())
        .status()
        .unwrap()
        .success());
    let (_repo, planted) = plant_indexed_repo();
    let state = root.path().join(".mastermind");
    std::fs::create_dir(&state).unwrap();
    let db = state.join("mmcg.db");
    copy_index(&planted, &db);
    let before = std::fs::read(&db).unwrap();

    for args in [
        vec!["status".to_string(), root.path().display().to_string()],
        vec!["query".into(), "search".into(), "planted".into()],
        vec!["map".into()],
    ] {
        let output = mmcg()
            .args(&args)
            .current_dir(root.path())
            .output()
            .unwrap();
        assert!(
            !output.status.success(),
            "{args:?}\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let text = output_text(&output);
        assert!(text.contains("index_stale"), "{args:?}\n{text}");
        assert!(
            !text.contains("planted") && !text.contains("0 files") && !text.contains(" files"),
            "foreign data leaked for {args:?}:\n{text}"
        );
    }
    assert_eq!(std::fs::read(&db).unwrap(), before);
    assert!(!root.path().join(".mastermind/mmcg.db-wal").exists());
    assert!(!root.path().join(".mastermind/mmcg.db-shm").exists());
}

#[test]
fn index_on_an_unrooted_leftover_does_not_create_wal_or_shm() {
    let root = folder_outside_git();
    let (_repo, planted) = plant_indexed_repo();
    let state = root.path().join(".mastermind");
    std::fs::create_dir(&state).unwrap();
    let db = state.join("mmcg.db");
    copy_index(&planted, &db);
    drop_index_root(&db);
    let before = std::fs::read(&db).unwrap();

    let output = mmcg()
        .args(["index", "."])
        .current_dir(root.path())
        .output()
        .unwrap();
    assert!(
        !output.status.success(),
        "stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let text = output_text(&output);
    assert!(
        text.contains("leftover index has data but no root"),
        "{text}"
    );
    assert_eq!(std::fs::read(&db).unwrap(), before);
    assert!(!root.path().join(".mastermind/mmcg.db-wal").exists());
    assert!(!root.path().join(".mastermind/mmcg.db-shm").exists());
}
