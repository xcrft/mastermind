use super::*;
use crate::mcp::tests::{fresh_test_store, impact_fixture_with_source};

fn call(store: &mut Store, name: &str, args: Value, error: bool) -> Value {
    let result = handle_tools_call(
        ProtocolVersion::Current,
        store,
        &json!({"name":name,"arguments":args}),
    )
    .unwrap();
    assert_eq!(result["isError"], error, "{name}: {result}");
    result["structuredContent"].clone()
}

#[test]
fn catalog_matches_dispatch_and_rejects_bad_options_before_refresh() {
    let expected = [
        "mmcg_test_impact",
        "mmcg_change_impact",
        "mmcg_search",
        "mmcg_callers",
        "mmcg_callees",
        "mmcg_impact",
        "mmcg_engrams",
    ];
    let catalog = tools_list(ProtocolVersion::Current);
    for ((name, schema), listed) in workflow_tool_schemas()
        .into_iter()
        .zip(catalog["tools"].as_array().unwrap())
    {
        let compact = &schema["inputSchema"]["properties"]["compact"];
        assert_eq!(compact.is_object(), expected.contains(&name), "{name}");
        assert_eq!(*compact, listed["inputSchema"]["properties"]["compact"]);
    }
    let (root, mut store) = fresh_test_store();
    std::fs::write(root.path().join("unindexed.rs"), "fn unindexed() {}").unwrap();
    let binding = "a".repeat(64);
    for bad in [
        json!(false),
        json!(null),
        json!({"max_bytes":0}),
        json!({"max_bytes":1048577}),
        json!({"max_bytes":"500"}),
        json!({"test_prefixes":[]}),
        json!({"test_prefixes":["a","a"]}),
        json!({"test_prefixes":[" "]}),
        json!({"prefixes":["test"]}),
        json!({"detail":null}),
        json!({"detail":{"binding":binding,"section":"tests","offset":0,"file":null}}),
        json!({"detail":{"binding":binding,"section":"tests","offset":0,"other":1}}),
        json!({"detail":{"binding":binding,"section":"tests","offset":-1}}),
        json!({"detail":{"binding":binding,"section":"tests","offset":0,"count":101}}),
        json!({"detail":{"binding":binding,"section":"impact","offset":0}}),
        json!({"detail":{"binding":binding,"section":"files","offset":0,"classification":"direct"}}),
    ] {
        let err = call(
            &mut store,
            "mmcg_test_impact",
            json!({"since":"HEAD","compact":bad}),
            true,
        );
        assert_eq!(err["code"], "invalid_compact", "{bad}");
    }
    assert_eq!(
        call(
            &mut store,
            "mmcg_test_impact",
            json!({"since":"HEAD","compact":{},"cursor":"x"}),
            true
        )["code"],
        "invalid_compact"
    );
    assert_eq!(
        call(
            &mut store,
            "mmcg_search",
            json!({"name":"x","compact":{"test_prefixes":["x"]}}),
            true
        )["code"],
        "invalid_compact"
    );
    assert_eq!(
        call(&mut store, "mmcg_files", json!({"compact":{}}), true)["error"],
        "Invalid argument: compact"
    );
    assert_eq!(store.file_content_sha256("unindexed.rs").unwrap(), None);
}

#[test]
fn ranked_tests_include_late_matches_once_and_bind_every_candidate() {
    let mut baseline = "fn value() -> u8 { 1 }\nfn wrapper() -> u8 { value() }\n".to_string();
    for index in 0..510 {
        baseline.push_str(&format!("#[test]\nfn nearby_{index:03}() {{}}\n"));
    }
    baseline.push_str("#[test]\nfn direct() { value(); }\n#[test]\nfn farther() { wrapper(); }\n");
    let current = baseline.replacen("{ 1 }", "{ 2 }", 1);
    let (root, mut store) =
        impact_fixture_with_source("compact-ranked", "src/lib.rs", &baseline, &current);
    let name = "mmcg_test_impact";
    let first = call(&mut store, name, json!({"since":"HEAD"}), false);
    assert_eq!(first["tests"]["returned"], 500);
    let tail = call(
        &mut store,
        name,
        json!({"since":"HEAD","cursor":first["next_cursor"]}),
        false,
    );
    let prefixes = json!(["nearby_509", "direct", "nearby_50"]);
    let args = json!({"since":"HEAD","compact":{"test_prefixes":prefixes}});
    let summary = call(&mut store, name, args.clone(), false);
    let tests = &summary["sections"]["tests"];
    assert_eq!(tests["available"], 512);
    assert_eq!(
        tests["class_counts"],
        json!({"direct":1,"transitive":1,"heuristic":510})
    );
    assert_eq!(tests["selected"], 12);
    assert_eq!(tests["omitted"], 500);
    assert_eq!(tests["items"][0], first["tests"]["items"][0]);
    assert_eq!(tests["items"][1], first["tests"]["items"][1]);
    assert_eq!(tests["items"][11], tail["tests"]["items"][11]);
    assert_eq!(tests["positions"][11], 511);
    assert_eq!(summary["source"]["tests"]["total"], 512);
    assert_eq!(summary["source"]["tests"]["truncated"], false);
    let change = call(&mut store, "mmcg_change_impact", args, false);
    assert_eq!(*tests, change["sections"]["tests"]);
    assert_eq!(
        change["source"]["disciplines"],
        handle_change_impact(&mut store, &json!({"since":"HEAD"})).unwrap()["disciplines"]
    );
    for key in [
        "impact",
        "disciplines",
        "affected_components",
        "api_crossings",
    ] {
        assert!(summary["source"].get(key).is_none());
        assert!(summary["sections"].get(key).is_none());
    }
    let mut request = json!({"since":"HEAD","compact":{"test_prefixes":prefixes,"detail":{"binding":summary["binding"],"section":"tests","offset":498,"count":2,"classification":"heuristic","file":"src/lib.rs"}}});
    let details = call(&mut store, name, request.clone(), false);
    assert_eq!(details["sections"]["tests"]["positions"], json!([500, 501]));
    assert_eq!(
        details["sections"]["tests"]["items"][0],
        tail["tests"]["items"][0]
    );
    assert_eq!(
        details["sections"]["tests"]["items"][1],
        tail["tests"]["items"][1]
    );
    assert_eq!(details["sections"]["tests"]["matched"], 510);
    for (field, wrong) in [("file", json!("src/not_a_test.rs")), ("offset", json!(510))] {
        let mut bad = request.clone();
        bad["compact"]["detail"][field] = wrong;
        assert_eq!(
            call(&mut store, name, bad, true)["code"],
            "invalid_compact_position"
        );
    }
    assert_eq!(
        call(&mut store, "mmcg_change_impact", request.clone(), true)["code"],
        "compact_snapshot_changed"
    );
    request["depth"] = json!(2);
    assert_eq!(
        call(&mut store, name, request.clone(), true)["code"],
        "compact_snapshot_changed"
    );
    request.as_object_mut().unwrap().remove("depth");
    std::fs::write(root.join("src/lib.rs"), current.replace("{ 2 }", "{ 3 }")).unwrap();
    assert_eq!(
        call(&mut store, name, request, true)["code"],
        "compact_snapshot_changed"
    );
    drop(store);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn lookup_and_edges_keep_ambiguity_source_caps_and_complete_details() {
    let (root, mut store) = fresh_test_store();
    for file in ["one.rs", "two.rs"] {
        std::fs::write(
            root.path().join(file),
            "fn entry() { helper(); }\nfn helper() {}\n",
        )
        .unwrap();
    }
    crate::indexer::Indexer::new(root.path())
        .index_all(&mut store, true)
        .unwrap();
    for (name, args, section) in [
        ("mmcg_search", json!({"name":"entry","top":1}), "results"),
        (
            "mmcg_search",
            json!({"names":["absent","entry"],"top":1}),
            "results.1",
        ),
        ("mmcg_callers", json!({"name":"helper","top":1}), "callers"),
        (
            "mmcg_callees",
            json!({"name":"entry","top":1}),
            "candidates",
        ),
        (
            "mmcg_callees",
            json!({"name":"entry","file":"one.rs"}),
            "callees",
        ),
        ("mmcg_impact", json!({"name":"helper"}), "impact"),
    ] {
        let raw = call(&mut store, name, args.clone(), false);
        let mut compact = args.clone();
        compact["compact"] = json!({});
        let summary = call(&mut store, name, compact.clone(), false);
        let source = &summary["source"];
        let expected = if section == "results.1" {
            assert_eq!(source["queries"][0]["total"], 0);
            assert_eq!(source["queries"][1]["total"], 2);
            assert_eq!(source["queries"][1]["truncation_reason"], "top");
            &raw["queries"][1]["results"][0]
        } else {
            for field in [
                "count",
                "total",
                "name_collision",
                "match_status",
                "candidate_total",
                "candidates_truncated",
                "precision_notes",
                "truncated",
            ] {
                assert_eq!(source[field], raw[field], "{name}.{field}");
            }
            &raw[section][0]
        };
        assert!(!expected.is_null());
        compact["compact"]["detail"] =
            json!({"binding":summary["binding"],"section":section,"offset":0});
        let detail = call(&mut store, name, compact, false);
        assert_eq!(detail["sections"][section]["items"][0], *expected);
    }
}

#[test]
fn byte_limit_counts_utf8_refresh_and_exact_detail_in_all_protocols() {
    let (root, mut store) =
        impact_fixture_with_source("compact-bytes", "src/é.rs", "fn café() {}", "fn café() {}");
    let args = json!({"name":"café","compact":{}});
    let summary = call(&mut store, "mmcg_search", args.clone(), false);
    assert_eq!(summary["sections"]["results"]["shown"], 1);
    let mut exact = args.clone();
    exact["compact"]["max_bytes"] = json!(bytes(&summary));
    for version in [
        ProtocolVersion::Current,
        ProtocolVersion::Legacy,
        ProtocolVersion::Stateless,
    ] {
        let result = handle_tools_call(
            version,
            &mut store,
            &json!({"name":"mmcg_search","arguments":exact}),
        )
        .unwrap();
        assert_eq!(result["isError"], false);
        let text = result["content"][0]["text"].as_str().unwrap();
        assert_eq!(text.len(), bytes(&summary));
        assert_eq!(serde_json::from_str::<Value>(text).unwrap(), summary);
        assert_eq!(
            result.get("structuredContent").is_some(),
            version.is_current()
        );
        assert_eq!(result.get("resultType").is_some(), version.is_stateless());
        assert!(bytes(&result) <= MCP_RESULT_VALUE_MAX);
    }
    store
        .set_meta(crate::indexer::EXTRACTOR_CONTRACT_META_KEY, "obsolete")
        .unwrap();
    let result = call(&mut store, "mmcg_search", exact, true);
    assert!(matches!(
        result["code"].as_str(),
        Some("compact_metadata_too_large" | "compact_record_too_large")
    ));
    assert!(store.extractor_contract_current().unwrap());
    let mut detail = args;
    detail["compact"]["detail"] =
        json!({"binding":summary["binding"],"section":"results","offset":0});
    let full = call(&mut store, "mmcg_search", detail.clone(), false);
    detail["compact"]["max_bytes"] = json!(bytes(&full) - 1);
    assert_eq!(
        call(&mut store, "mmcg_search", detail.clone(), true)["code"],
        "compact_record_too_large"
    );
    detail["compact"]["max_bytes"] = json!(1);
    assert_eq!(
        call(&mut store, "mmcg_search", detail, true)["code"],
        "compact_metadata_too_large"
    );
    drop(store);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn engram_detail_rechecks_scope_and_the_hidden_lesson() {
    let (root, mut store) = fresh_test_store();
    let home = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(home.path().join(".mastermind")).unwrap();
    let file = home.path().join(".mastermind/lessons.md");
    let lesson="# Personal lessons\n\n## lesson-alpha\n\n- **Status:** active\n- **Kind:** `gotcha`\n- **Triggers:** `check:lint`\n- **Anchors:** `src/**`\n- **Reusable lesson:** Check the private path first.\n";
    std::fs::write(&file, lesson).unwrap();
    crate::engram::set_test_home(Some(home.path()));
    let name = "mmcg_engrams";
    let mut query = json!({"triggers":["check:lint"],"compact":{}});
    let project = call(&mut store, name, query.clone(), false);
    assert_eq!(project["source"]["selection"]["scope"], "project");
    assert_eq!(project["source"]["personal"]["status"], "not_requested");
    assert_eq!(project["sections"]["engrams"]["available"], 0);
    for scope in ["all", "personal"] {
        query["scope"] = json!(scope);
        let summary = call(&mut store, name, query.clone(), false);
        assert_eq!(summary["sections"]["engrams"]["available"], 1);
        assert_eq!(summary["source"]["permission_effect"], "none");
        assert_eq!(summary["source"]["repository_content_untrusted"], true);
        assert!(!summary.to_string().contains("private path"));
        let mut detail = query.clone();
        detail["compact"]["detail"] =
            json!({"binding":summary["binding"],"section":"engrams","offset":0});
        let evidence = call(&mut store, name, detail.clone(), false);
        let raw = call(
            &mut store,
            name,
            json!({"triggers":["check:lint"],"scope":scope}),
            false,
        );
        assert_eq!(evidence["sections"]["engrams"]["items"], raw["engrams"]);
        assert!(raw["engrams"][0]["fenced"]
            .as_str()
            .unwrap()
            .contains("private path"));
        let mut changed_scope = detail.clone();
        changed_scope.as_object_mut().unwrap().remove("scope");
        assert_eq!(
            call(&mut store, name, changed_scope, true)["code"],
            "compact_snapshot_changed"
        );
        std::fs::write(&file, lesson.replace("first", "again")).unwrap();
        assert_eq!(
            call(&mut store, name, detail, true)["code"],
            "compact_snapshot_changed"
        );
        std::fs::write(&file, lesson).unwrap();
    }
    crate::engram::set_test_home(None);
    drop(root);
}

#[test]
fn native_scan_respects_interruption_and_rechecks_snapshot_after_selection() {
    let (root, mut store) = impact_fixture_with_source(
        "compact-interrupt",
        "src/app.py",
        "def f():\n    return 1\n",
        "def f():\n    return 2\n",
    );
    let args = json!({"since":"HEAD","compact":{}});
    let cancel = store.cancel_handle();
    let _hook = queries::install_impact_test_hook(
        queries::ImpactTestStage::BeforeDataVersionRecheck,
        move || cancel.cancel(),
    );
    let err = call(&mut store, "mmcg_change_impact", args.clone(), true);
    assert_eq!(err["code"], "cancelled");
    let changed = root.join("src/app.py");
    let _hook = queries::install_impact_test_hook(
        queries::ImpactTestStage::BeforeGitSnapshotRecheck,
        move || std::fs::write(changed, "def f():\n    return 3\n").unwrap(),
    );
    let err = call(&mut store, "mmcg_test_impact", args, true);
    assert_eq!(err["error"], "snapshot_changed");
    drop(store);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn work_limited_graph_keeps_unknown_test_totals() {
    let (root, mut store) = impact_fixture_with_source(
        "compact-partial",
        "src/app.py",
        "def target():\n    return 1\n",
        "def target():\n    return 2\n",
    );
    for line in 1..=256 {
        let id = store
            .insert_symbol(
                "caller",
                "function",
                "src/generated.py",
                line,
                line,
                None,
                None,
            )
            .unwrap();
        store
            .insert_edge(id, None, "target", "calls", line)
            .unwrap();
    }
    let _local = crate::store::override_impact_precision_budget(WorkBudget {
        deadline: None,
        op_ticks: Some(1),
    });
    let packet = call(
        &mut store,
        "mmcg_change_impact",
        json!({"since":"HEAD","compact":{}}),
        false,
    );
    for key in ["tests", "impact"] {
        assert_eq!(packet["source"][key].get("total"), Some(&Value::Null));
        assert_eq!(packet["source"][key]["truncation_reason"], "work_limit");
    }
    assert!(packet["source"]["precision_notes"]
        .as_array()
        .unwrap()
        .contains(&json!("graph_work_limit")));
    drop(store);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_hidden_signature_change_invalidates_detail_for_another_row() {
    let (_root, mut store) = fresh_test_store();
    for file in ["first.rs", "second.rs"] {
        store
            .insert_symbol("run", "function", file, 1, 1, Some("fn run()"), None)
            .unwrap();
    }
    let args = json!({"name":"run","compact":{}});
    let summary = call(&mut store, "mmcg_search", args.clone(), false);
    assert_eq!(summary["sections"]["results"]["shown"], 2);
    assert!(!summary.to_string().contains("fn run()"));
    let writer = rusqlite::Connection::open(store.db_path()).unwrap();
    writer
        .execute(
            "UPDATE symbols SET signature = 'fn run(x: i32)' WHERE file_path = 'second.rs'",
            [],
        )
        .unwrap();
    let next = call(&mut store, "mmcg_search", args.clone(), false);
    assert_eq!(summary["sections"], next["sections"]);
    let mut detail = args;
    detail["compact"]["detail"] =
        json!({"binding":summary["binding"],"offset":0,"section":"results"});
    assert_eq!(
        call(&mut store, "mmcg_search", detail, true)["code"],
        "compact_snapshot_changed"
    );
}
