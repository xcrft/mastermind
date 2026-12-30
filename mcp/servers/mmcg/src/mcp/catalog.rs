use super::{err, ok, render_tools, tools_list, JsonRpcResponse, ProtocolVersion, ToolDef, TOOLS};
use serde_json::{json, Value};

const KEY: &str = "io.github.xcrft/mmcg-catalog";
const VERSION: u64 = 1;
const MAX_NAMES: usize = 8;

pub(super) fn capabilities() -> Value {
    json!({
        "tools": { "listChanged": false },
        "experimental": { KEY: { "version": VERSION } }
    })
}

pub(super) fn list(version: ProtocolVersion, params: &Value, id: Value) -> JsonRpcResponse {
    let Some(selection) = params["_meta"].get(KEY) else {
        return ok(id, tools_list(version));
    };
    if params.get("cursor").is_none() {
        if let Some(result) = selected_tools(version, selection, TOOLS) {
            return ok(id, result);
        }
    }
    err(id, -32602, "Invalid tool catalog selection".into())
}

fn selected_tools(
    version: ProtocolVersion,
    selection: &Value,
    registry: &[ToolDef],
) -> Option<Value> {
    let names = selection.get("names")?.as_array()?;
    if selection.as_object()?.len() != 2
        || selection["version"] != VERSION
        || names.len() > MAX_NAMES
    {
        return None;
    }
    let mut selected = Vec::with_capacity(names.len());
    for (i, name) in names.iter().enumerate() {
        let exact = name.as_str()?;
        if names[..i].contains(name) {
            return None;
        }
        selected.push(registry.iter().find(|tool| tool.name == exact)?);
    }
    let mut result = render_tools(version, selected.into_iter());
    let inventory: Vec<_> = registry.iter().map(|tool| tool.name).collect();
    result["_meta"][KEY] = json!({ "version": VERSION, "names": inventory });
    Some(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp::{
        handle_notification, handle_request, read_only_tool, tests::fresh_test_store, SessionState,
        CLIENT_CAPABILITIES_META_KEY, PROTOCOL_VERSION_META_KEY,
    };

    #[test]
    fn catalog_selection_preserves_every_entry_and_protocol_envelope() {
        let (_root, mut store) = fresh_test_store();
        for version in [
            ProtocolVersion::Legacy,
            ProtocolVersion::Current,
            ProtocolVersion::Stateless,
        ] {
            let mut state = SessionState::Cold;
            let mut params = json!({"_meta": {"progressToken": 12}});
            let discovery = if version.is_stateless() {
                params["_meta"][PROTOCOL_VERSION_META_KEY] = json!(version.as_str());
                params["_meta"][CLIENT_CAPABILITIES_META_KEY] = json!({});
                handle_request(&mut state, &mut store, "server/discover", &params, json!(1))
            } else {
                let init = json!({
                    "protocolVersion": version.as_str(), "capabilities": {},
                    "clientInfo": {"name": "test", "version": "1"}
                });
                let reply = handle_request(&mut state, &mut store, "initialize", &init, json!(1));
                handle_notification(&mut state, "notifications/initialized");
                reply
            };
            let capabilities = discovery.result.unwrap()["capabilities"].take();
            assert_eq!(capabilities["tools"], json!({"listChanged": false}));
            assert_eq!(capabilities["experimental"][KEY], json!({"version": 1}));
            let expected_state = state;
            let mut list = |request: &Value| {
                let response =
                    handle_request(&mut state, &mut store, "tools/list", request, json!(2));
                assert_eq!(state, expected_state);
                response
            };
            let full = list(&params).result.unwrap();
            assert!(full["_meta"].get(KEY).is_none());
            let tools = full["tools"].as_array().unwrap();
            let inventory: Vec<_> = tools.iter().map(|tool| &tool["name"]).collect();
            let reversed: Vec<_> = tools.iter().rev().collect();
            for batch in (0..8).map(|n| &reversed[..n]).chain(reversed.chunks(8)) {
                let names: Vec<_> = batch.iter().map(|tool| &tool["name"]).collect();
                let mut selected = params.clone();
                selected["_meta"][KEY] = json!({"version": 1, "names": names});
                let mut expected = full.clone();
                expected["tools"] = json!(batch);
                expected["_meta"][KEY] = json!({"version": 1, "names": inventory});
                assert_eq!(list(&selected).result.unwrap(), expected);
            }
            let mut mixed = params.clone();
            mixed["_meta"][KEY] = json!({"version": 1, "names": []});
            mixed["cursor"] = Value::Null;
            assert_eq!(list(&mixed).error.unwrap().code, -32602);
            assert_eq!(list(&params).result.unwrap(), full);
        }
    }

    #[test]
    fn catalog_rejects_malformed_requests_without_echoing_input() {
        let too_many: Vec<_> = TOOLS.iter().take(9).map(|tool| tool.name).collect();
        for bad in [
            Value::Null,
            json!([]),
            json!({"version": 1}),
            json!({"names": []}),
            json!({"version": true, "names": []}),
            json!({"version": 2, "names": []}),
            json!({"version": 1, "names": [], "limit": 1}),
            json!({"version": 1, "names": "mmcg_search"}),
            json!({"version": 1, "names": [42]}),
            json!({"version": 1, "names": ["mmcg_search", "mmcg_search"]}),
            json!({"version": 1, "names": ["mmcg_search "]}),
            json!({"version": 1, "names": ["x".repeat(4096)]}),
            json!({"version": 1, "names": too_many}),
        ] {
            let params = json!({"_meta": {KEY: bad}});
            let reply = list(ProtocolVersion::Current, &params, json!(1));
            assert!(reply.result.is_none());
            let error = reply.error.unwrap();
            assert_eq!(error.code, -32602);
            assert!(error.message.len() <= 64 && error.data.is_none());
        }
    }

    #[test]
    fn catalog_validates_the_whole_selection_before_constructing_only_requested_schemas() {
        let registry = [
            read_only_tool(
                "unused",
                || panic!("unexpected schema construction"),
                TOOLS[0].handler,
            ),
            read_only_tool(
                "selected",
                || json!({"name":"selected", "inputSchema":{}}),
                TOOLS[0].handler,
            ),
        ];
        let select = |names| {
            selected_tools(
                ProtocolVersion::Current,
                &json!({"version":1,"names":names}),
                &registry,
            )
        };
        assert!(select(json!(["unused", "missing"])).is_none());
        assert_eq!(select(json!([])).unwrap()["tools"], json!([]));
        assert_eq!(
            select(json!(["selected"])).unwrap()["tools"][0]["name"],
            "selected"
        );
    }
}
