use mmcg::{indexer::Indexer, store::Store};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::path::Path;
use std::process::{Command, Output};

fn git(root: &Path, args: &[&str]) {
    let output = Command::new("git")
        .current_dir(root)
        .args(args)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
}

fn run(root: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_mmcg"))
        .current_dir(root)
        .arg("--index")
        .arg(root.join("graph.db"))
        .args(args)
        .env("MMCG_QUERY_BUDGET_MS", "60000")
        .output()
        .unwrap()
}

fn success(root: &Path, args: &[&str]) -> Value {
    let output = run(root, args);
    assert!(output.status.success(), "{output:?}");
    serde_json::from_slice(&output.stdout).unwrap()
}

fn refresh_signatures(
    path: &str,
    baseline: &str,
    current: &str,
    contract: &str,
    stale_signatures: &[(&str, &str)],
) -> (Value, Value) {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    git(root, &["init", "-q", "--initial-branch=main"]);
    git(root, &["config", "user.email", "test@example.com"]);
    git(root, &["config", "user.name", "Test"]);
    git(root, &["config", "commit.gpgsign", "false"]);
    std::fs::write(root.join(".gitignore"), "graph.db*\n").unwrap();
    let file = root.join(path);
    std::fs::create_dir(file.parent().unwrap()).unwrap();
    std::fs::write(&file, baseline).unwrap();
    git(root, &["add", "."]);
    git(root, &["commit", "-q", "-m", "baseline"]);
    git(root, &["tag", "baseline"]);
    std::fs::write(&file, current).unwrap();
    git(root, &["add", path]);
    git(root, &["commit", "-q", "-m", "change signature"]);

    let db = root.join("graph.db");
    let mut store = Store::open(&db).unwrap();
    let indexer = Indexer::new(root);
    indexer.index_all(&mut store, false).unwrap();
    assert_eq!(
        store.file_content_sha256(path).unwrap(),
        Some(mmcg::hex::encode(&Sha256::digest(current.as_bytes())))
    );
    let connection = rusqlite::Connection::open(&db).unwrap();
    for &(name, signature) in stale_signatures {
        connection
            .execute(
                "UPDATE symbols SET signature = ?1 WHERE name = ?2",
                [signature, name],
            )
            .unwrap();
    }
    drop(connection);
    store
        .set_meta(mmcg::indexer::EXTRACTOR_CONTRACT_META_KEY, contract)
        .unwrap();

    let impact_args = ["impact", "--since", "baseline", "--format", "json"];
    let diff_args = ["query", "symbols-changed-since", "baseline"];
    for args in [impact_args.as_slice(), diff_args.as_slice()] {
        let output = run(root, args);
        assert!(!output.status.success(), "{args:?}: {output:?}");
        assert!(output.stdout.is_empty(), "{args:?}: {output:?}");
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("index_stale"),
            "{output:?}"
        );
    }
    assert!(!store.extractor_contract_current().unwrap());
    let symbols = store.symbols_in_file(path).unwrap();
    for &(name, signature) in stale_signatures {
        let symbol = symbols.iter().find(|symbol| symbol.name == name).unwrap();
        assert_eq!(
            symbol.signature.as_deref(),
            Some(signature),
            "{path}: {name}"
        );
    }

    let stats = indexer.index_all(&mut store, false).unwrap();
    assert!(stats.extractor_contract_rebuilt);
    assert_eq!(stats.files_indexed, 1);
    let impact = success(root, &impact_args);
    assert_eq!(impact["tests"]["total"], 1);
    assert_eq!(impact["tests"]["items"][0]["classification"], "direct");
    assert_eq!(impact["tests"]["items"][0]["minimum_depth"], 0);
    assert!(impact["tests"]["items"][0]["evidence"]
        .as_array()
        .unwrap()
        .iter()
        .any(|e| e["kind"] == "changed_test_symbol" && e["seed"]["change"] == "signature_changed"));
    let diff = success(root, &diff_args);
    assert!(diff["added"].as_array().unwrap().is_empty());
    assert!(diff["removed"].as_array().unwrap().is_empty());
    (impact, diff)
}

#[test]
fn cli_rejects_old_attribute_signatures_until_index_refresh() {
    let baseline = "fn checks_value() {}\n#[cfg(feature = \"fixed\")]\nfn stable() {}\n";
    let (impact, diff) = refresh_signatures(
        "src/lib.rs",
        baseline,
        &format!("#[test]\n{baseline}"),
        "mmcg-extractors-v6",
        &[
            ("checks_value", "fn checks_value()"),
            ("stable", "fn stable()"),
        ],
    );
    assert_eq!(
        impact["changes"]["symbols"]["items"],
        json!([{
            "file": "src/lib.rs", "name": "checks_value", "kind": "function",
            "line": 2, "change": "signature_changed"
        }])
    );
    assert_eq!(
        diff["signature_changed"],
        json!([{
            "file": "src/lib.rs", "name": "checks_value", "kind": "function",
            "old_signature": "fn checks_value()", "new_signature": "#[test] fn checks_value()",
            "new_line": 2
        }])
    );
}

#[test]
fn cli_rejects_old_python_decorator_signatures_until_index_refresh() {
    let baseline = "import pytest\n@pytest.mark.parametrize(\"value\", [1])\ndef test_value(value):\n    assert value > 0\n";
    let (impact, diff) = refresh_signatures(
        "tests/test_values.py",
        baseline,
        &baseline.replace("[1]", "[2]"),
        "mmcg-extractors-v7",
        &[("test_value", "def test_value(value)")],
    );
    assert_eq!(
        impact["changes"]["symbols"]["items"],
        json!([{
            "file": "tests/test_values.py", "name": "test_value", "kind": "function",
            "line": 3, "change": "signature_changed"
        }])
    );
    assert_eq!(
        diff["signature_changed"],
        json!([{
            "file": "tests/test_values.py", "name": "test_value", "kind": "function",
            "old_signature": "@pytest.mark.parametrize(\"value\", [1])\ndef test_value(value)",
            "new_signature": "@pytest.mark.parametrize(\"value\", [2])\ndef test_value(value)",
            "new_line": 3
        }])
    );
}

#[test]
fn cli_same_name_methods_keep_the_changed_declaration_and_test() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    git(root, &["init", "-q", "--initial-branch=main"]);
    git(root, &["config", "user.email", "test@example.com"]);
    git(root, &["config", "user.name", "Test"]);
    git(root, &["config", "commit.gpgsign", "false"]);
    std::fs::write(root.join(".gitignore"), "graph.db*\n").unwrap();
    std::fs::create_dir(root.join("tests")).unwrap();
    let baseline = "class TestA:\n    def test_run(self):\n        assert 1 > 0\n\nclass TestB:\n    def test_run(self):\n        assert 2 > 0\n";
    std::fs::write(root.join("tests/test_scopes.py"), baseline).unwrap();
    git(root, &["add", "."]);
    git(root, &["commit", "-q", "-m", "baseline"]);
    git(root, &["tag", "baseline"]);
    let current = baseline.replace(
        "class TestB:\n    def test_run(self):",
        "class TestB:\n    def test_run(self, flag=False):",
    );
    std::fs::write(root.join("tests/test_scopes.py"), current).unwrap();
    let mut store = Store::open(root.join("graph.db")).unwrap();
    Indexer::new(root).index_all(&mut store, false).unwrap();
    let impact = success(root, &["impact", "--since", "baseline", "--format", "json"]);
    assert_eq!(
        impact["changes"]["symbols"]["items"],
        json!([{
            "file": "tests/test_scopes.py", "name": "test_run", "kind": "method",
            "line": 6, "change": "signature_changed"
        }])
    );
    let direct = impact["tests"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|test| test["minimum_depth"] == 0)
        .collect::<Vec<_>>();
    assert_eq!(direct.len(), 1);
    assert_eq!(direct[0]["symbol"]["line"], 6);
    let evidence = direct[0]["evidence"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["kind"] == "changed_test_symbol")
        .unwrap();
    assert_eq!(evidence["seed"]["line"], 6);
    git(root, &["add", "tests/test_scopes.py"]);
    git(root, &["commit", "-q", "-m", "change later method"]);
    let diff = success(root, &["query", "symbols-changed-since", "baseline"]);
    assert!(diff["added"].as_array().unwrap().is_empty());
    assert!(diff["removed"].as_array().unwrap().is_empty());
    assert_eq!(
        diff["signature_changed"],
        json!([{
            "file": "tests/test_scopes.py", "name": "test_run", "kind": "method",
            "old_signature": "def test_run(self)", "new_signature": "def test_run(self, flag=False)",
            "new_line": 6
        }])
    );
    drop(store);
}
