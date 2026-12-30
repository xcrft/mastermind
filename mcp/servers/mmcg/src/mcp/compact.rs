use super::*;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};

#[cfg(test)]
mod tests;

const DEFAULT_BYTES: usize = 20 * 1024;
const MAX_BYTES: usize = 1024 * 1024;
const MAX_DETAIL_ROWS: usize = 100;
const CLASSES: [&str; 3] = ["direct", "transitive", "heuristic"];

fn sections(name: &str) -> &'static [&'static str] {
    match name {
        "mmcg_test_impact" => &["tests", "files", "symbols"],
        "mmcg_change_impact" => &[
            "tests",
            "files",
            "symbols",
            "impact",
            "api_crossings",
            "affected_components",
        ],
        "mmcg_search" => &["results"],
        "mmcg_callers" => &["callers"],
        "mmcg_callees" => &["candidates", "callees"],
        "mmcg_impact" => &["impact"],
        "mmcg_engrams" => &["engrams"],
        _ => &[],
    }
}

pub(super) fn schema(name: &str) -> Option<Value> {
    let names = sections(name);
    if names.is_empty() {
        return None;
    }
    let mut keys: Vec<String> = names.iter().map(|s| s.to_string()).collect();
    if name == "mmcg_search" {
        keys.extend((0..queries::SEARCH_BATCH_MAX_NAMES).map(|i| format!("results.{i}")));
    }
    let mut schema = json!({
        "type":"object","additionalProperties":false,
        "description":"Pass {} for a bounded summary. Repeat the same query with detail to read complete records from a section. Incompatible with cursor.",
        "properties":{
            "max_bytes":{"type":"integer","minimum":1,"maximum":MAX_BYTES,"default":DEFAULT_BYTES},
            "detail":{"type":"object","additionalProperties":false,
                "required":["binding","section","offset"],
                "properties":{
                    "binding":{"type":"string","pattern":"^[a-f0-9]{64}$"},
                    "section":{"type":"string","enum":keys},
                    "offset":{"type":"integer","minimum":0,"maximum":u32::MAX,"description":"Zero-based position in source order after any test filters."},
                    "count":{"type":"integer","minimum":1,"maximum":MAX_DETAIL_ROWS,"default":1}
                }
            }
        }
    });
    if names.contains(&"tests") {
        schema["properties"]["test_prefixes"] = json!({
            "description":"Keep these exact, case-sensitive test name prefixes in addition to all direct and transitive matches.",
            "type":"array","minItems":1,"maxItems":queries::SEARCH_BATCH_MAX_NAMES,"uniqueItems":true,
            "items":{"type":"string","minLength":1,"maxLength":1024,"pattern":NON_BLANK_PATTERN}
        });
        let detail = &mut schema["properties"]["detail"]["properties"];
        detail["file"] = json!({"type":"string","minLength":1,"maxLength":4096,"pattern":NON_BLANK_PATTERN,"description":"Tests only. Exact repository-relative path."});
        detail["classification"] =
            json!({"type":"string","enum":CLASSES,"description":"Tests only."});
    }
    Some(schema)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Options {
    #[serde(default = "default_bytes")]
    max_bytes: usize,
    #[serde(default)]
    test_prefixes: Vec<String>,
    detail: Option<Detail>,
}

fn default_bytes() -> usize {
    DEFAULT_BYTES
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Detail {
    binding: String,
    section: String,
    offset: u32,
    count: Option<usize>,
    file: Option<String>,
    classification: Option<String>,
}

fn invalid(code: &'static str) -> HandlerError {
    HandlerError::StructuredInvalid { code }
}

impl Options {
    fn parse(name: &str, args: &Value) -> Result<Self, HandlerError> {
        let bad = || invalid("invalid_compact");
        let value = &args["compact"];
        let obj = value.as_object().ok_or_else(bad)?;
        if args.get("cursor").is_some()
            || obj.values().any(Value::is_null)
            || obj
                .get("detail")
                .is_some_and(|v| v.as_object().is_none_or(|d| d.values().any(Value::is_null)))
        {
            return Err(bad());
        }
        let options: Options = serde_json::from_value(value.clone()).map_err(|_| bad())?;
        let names = sections(name);
        if !(1..=MAX_BYTES).contains(&options.max_bytes)
            || (obj.contains_key("test_prefixes")
                && (!names.contains(&"tests")
                    || !queries::valid_search_batch_names(
                        &options
                            .test_prefixes
                            .iter()
                            .map(String::as_str)
                            .collect::<Vec<_>>(),
                    )))
        {
            return Err(bad());
        }
        if let Some(detail) = &options.detail {
            let valid_section = if name == "mmcg_search" && args.get("names").is_some() {
                args["names"].as_array().is_some_and(|names| {
                    (0..names.len().min(queries::SEARCH_BATCH_MAX_NAMES))
                        .any(|i| detail.section == format!("results.{i}"))
                })
            } else {
                names.contains(&detail.section.as_str())
            };
            if !valid_section
                || !crate::hex::is_lower(&detail.binding, 64)
                || !(1..=MAX_DETAIL_ROWS).contains(&detail.count.unwrap_or(1))
                || (detail.section != "tests"
                    && (detail.file.is_some() || detail.classification.is_some()))
                || detail.file.as_ref().is_some_and(|f| {
                    f.trim().is_empty() || f.len() > 4096 || f.chars().any(char::is_control)
                })
                || detail
                    .classification
                    .as_ref()
                    .is_some_and(|c| !CLASSES.contains(&c.as_str()))
            {
                return Err(bad());
            }
        }
        Ok(options)
    }
}

fn bind(hash: &mut Sha256, value: &impl Serialize) {
    serde_json::to_writer(
        crate::hex::Sha256Writer {
            hasher: hash,
            inner: io::sink(),
        },
        value,
    )
    .expect("compact binding uses JSON values and serializable query records");
    hash.update([0]);
}

fn bytes(value: &Value) -> usize {
    serde_json::to_vec(value).expect("JSON value").len()
}

struct TestSelection<'a> {
    options: &'a Options,
    digest: Sha256,
    counts: BTreeMap<String, usize>,
    available: usize,
    selected: usize,
    matched: usize,
    retained: usize,
    rows: Vec<(usize, Value)>,
}

impl TestSelection<'_> {
    fn visit(&mut self, test: queries::TestCandidate) {
        let position = self.available;
        self.available += 1;
        *self.counts.entry(test.classification.clone()).or_default() += 1;
        let heuristic = test.classification == "heuristic";
        if heuristic {
            // The component evidence of a heuristic is derived solely from its symbol.
            bind(&mut self.digest, &test.symbol);
        } else {
            bind(&mut self.digest, &test);
        }
        let selected = !heuristic
            || self
                .options
                .test_prefixes
                .iter()
                .any(|prefix| test.symbol.name.starts_with(prefix));
        self.selected += usize::from(selected);
        if let Some(detail) = &self.options.detail {
            if detail.section != "tests"
                || detail.file.as_ref().is_some_and(|f| f != &test.symbol.file)
                || detail
                    .classification
                    .as_ref()
                    .is_some_and(|c| c != &test.classification)
            {
                return;
            }
            self.matched += 1;
            if self.matched <= detail.offset as usize
                || self.rows.len() >= detail.count.unwrap_or(1)
            {
                return;
            }
        } else if !selected {
            return;
        }
        if self.retained < self.options.max_bytes {
            let row = json!(test);
            self.retained += bytes(&row);
            self.rows.push((position, row));
        }
    }
}

struct Section {
    metadata: Value,
    rows: Vec<(usize, Value)>,
}

impl Section {
    fn new(available: usize) -> Self {
        Self {
            metadata: json!({"available":available,"shown":0,"omitted":available,"items":[]}),
            rows: Vec::new(),
        }
    }
}

fn change(
    store: &mut Store,
    name: &str,
    args: &Value,
    options: &Options,
    digest: &mut Sha256,
) -> Result<(Value, Section), HandlerError> {
    let mut selection = TestSelection {
        options,
        digest: Sha256::new(),
        counts: BTreeMap::new(),
        available: 0,
        selected: 0,
        matched: 0,
        retained: 0,
        rows: Vec::new(),
    };
    let (response, _) =
        run_change_impact_with_engine(store, args, |store, root, since, depth, top| {
            queries::change_impact_ranked(
                store,
                root,
                since,
                depth,
                top,
                queries::RankedTests::Visit(&mut |test| selection.visit(test)),
            )
        })?;
    digest.update(selection.digest.finalize());
    bind(digest, &response.snapshot_token);
    let mut source = if name == "mmcg_test_impact" {
        test_impact_projection(&response)
    } else {
        serde_json::to_value(response)
    }
    .map_err(|e| HandlerError::internal("serialize_response", e))?;
    let tests = source["tests"].as_object_mut().unwrap();
    tests.remove("items");
    tests.remove("returned");
    let limits = source["limits"].as_object_mut().unwrap();
    let page = limits.remove("tests").unwrap();
    limits.insert("raw_test_page".into(), page);
    let mut section = Section::new(selection.available);
    section.metadata["positions"] = json!([]);
    section.metadata["class_counts"] = json!(selection.counts);
    section.metadata["selected"] = json!(selection.selected);
    if options
        .detail
        .as_ref()
        .is_some_and(|d| d.section == "tests")
    {
        section.metadata["matched"] = json!(selection.matched);
    }
    section.rows = selection.rows;
    Ok((source, section))
}

fn summarize(item: &mut Value, section: &str, precision: &mut Vec<Value>) {
    if section == "engrams" {
        item.as_object_mut().unwrap().retain(|k, _| {
            matches!(
                k.as_str(),
                "id" | "scope" | "needs_reverify" | "score" | "strength" | "last_verified"
            )
        });
        return;
    }
    let symbol = if item["symbol"].is_object() {
        &mut item["symbol"]
    } else {
        item
    };
    let fields = symbol.as_object_mut().unwrap();
    fields.remove("signature");
    fields.remove("decorators");
    if let Some(value) = fields.remove("precision") {
        let index = precision
            .iter()
            .position(|v| *v == value)
            .unwrap_or_else(|| {
                precision.push(value);
                precision.len() - 1
            });
        fields.insert("precision_index".into(), json!(index));
    }
}

fn collect_sections(
    name: &str,
    source: &mut Value,
    tests: Option<Section>,
) -> Vec<(String, Section)> {
    let mut sections_out = Vec::new();
    if let Some(tests) = tests {
        sections_out.push(("tests".to_string(), tests));
    }
    let mut add = |key: String, container: &mut Value, field: &str| {
        let Value::Array(values) = container.as_object_mut().unwrap().remove(field).unwrap() else {
            unreachable!("query section is an array");
        };
        let mut section = Section::new(values.len());
        section.rows = values.into_iter().enumerate().collect();
        sections_out.push((key, section));
    };
    if let Some(queries) = source.get_mut("queries").and_then(Value::as_array_mut) {
        for (index, query) in queries.iter_mut().enumerate() {
            add(format!("results.{index}"), query, "results");
        }
    } else {
        for &key in sections(name) {
            match key {
                "tests" => {}
                "files" | "symbols" => add(key.into(), &mut source["changes"][key], "items"),
                _ if source[key].is_object() => add(key.into(), &mut source[key], "items"),
                _ => add(key.into(), source, key),
            }
        }
    }
    sections_out
}

fn digits(n: usize) -> usize {
    n.checked_ilog10().unwrap_or(0) as usize + 1
}

fn fill_section(out: &mut Value, rows: Vec<(usize, Value)>, remaining: &mut usize) {
    let available = out["available"].as_u64().unwrap() as usize;
    let mut shown = 0;
    for (position, row) in rows {
        let omitted = available - shown;
        let mut extra = bytes(&row) + usize::from(shown > 0) + digits(shown + 1) - digits(shown)
            + digits(omitted - 1)
            - digits(omitted);
        if out.get("positions").is_some() {
            extra += digits(position) + usize::from(shown > 0);
        }
        if extra > *remaining {
            break;
        }
        *remaining -= extra;
        if let Some(positions) = out.get_mut("positions") {
            positions.as_array_mut().unwrap().push(json!(position));
        }
        out["items"].as_array_mut().unwrap().push(row);
        shown += 1;
    }
    out["shown"] = json!(shown);
    out["omitted"] = json!(available - shown);
}

pub(super) fn invoke(
    store: &mut Store,
    tool: &ToolDef,
    args: &Value,
) -> Result<Value, HandlerError> {
    let options = Options::parse(tool.name, args)?;
    let mut query = args.clone();
    query.as_object_mut().unwrap().remove("compact");
    let mut digest = Sha256::new();
    bind(
        &mut digest,
        &("compact-v1", tool.name, &query, &options.test_prefixes),
    );
    let version = store
        .data_version()
        .map_err(|_| HandlerError::SnapshotChanged)?;
    let (mut source, tests) = if sections(tool.name).contains(&"tests") {
        let (source, tests) = change(store, tool.name, &query, &options, &mut digest)?;
        (source, Some(tests))
    } else {
        ((tool.handler)(store, &query)?, None)
    };
    let root = store
        .meta_value("index_root")
        .map_err(|_| HandlerError::SnapshotChanged)?;
    bind(&mut digest, &root);
    bind(&mut digest, &source);
    let mut data = collect_sections(tool.name, &mut source, tests);
    let mut precision = Vec::new();
    if source["matched"].is_object() {
        summarize(&mut source["matched"], "candidates", &mut precision);
    }
    let mut files = BTreeSet::new();
    for (key, section) in &mut data {
        if store.work_interrupted() {
            return Err(HandlerError::WorkLimitExceeded);
        }
        if key == "tests" {
            continue;
        }
        if !sections(tool.name).contains(&"tests") {
            for (_, row) in &section.rows {
                let symbol = row.get("symbol").unwrap_or(row);
                let locations = symbol["locations"].as_array().into_iter().flatten();
                for location in std::iter::once(symbol).chain(locations) {
                    if let Some(path) = location["file"].as_str() {
                        files.insert(path.to_owned());
                    }
                }
            }
        }
        if let Some(detail) = &options.detail {
            if detail.section == *key {
                section.rows = section
                    .rows
                    .drain(..)
                    .skip(detail.offset as usize)
                    .take(detail.count.unwrap_or(1))
                    .collect();
            } else {
                section.rows.clear();
            }
        } else {
            for (_, item) in &mut section.rows {
                summarize(item, key, &mut precision);
            }
        }
    }
    for file in files {
        if store.work_interrupted() {
            return Err(HandlerError::WorkLimitExceeded);
        }
        let hash = store
            .file_content_sha256(&file)
            .map_err(|_| HandlerError::SnapshotChanged)?;
        bind(&mut digest, &(file, hash));
    }
    let binding = crate::hex::encode(&digest.finalize());
    if let Some(detail) = &options.detail {
        if detail.binding != binding {
            return Err(invalid("compact_snapshot_changed"));
        }
        if data.iter().all(|(_, s)| s.rows.is_empty()) {
            return Err(invalid("invalid_compact_position"));
        }
    }
    let mut result = report_extractor_rebuild(
        store,
        json!({
            "compact_version":1,"binding":binding,"sections":{},"source":source
        }),
    );
    if !precision.is_empty() {
        result["precision"] = Value::Array(precision);
    }
    for (key, section) in &mut data {
        result["sections"][key.as_str()] = section.metadata.take();
    }
    let mut remaining = options
        .max_bytes
        .checked_sub(bytes(&result))
        .ok_or_else(|| invalid("compact_metadata_too_large"))?;
    let mut requested = false;
    let mut shown = false;
    for (key, section) in data {
        let out = &mut result["sections"][&key];
        requested |= !section.rows.is_empty();
        fill_section(out, section.rows, &mut remaining);
        shown |= out["shown"] != 0;
    }
    if requested && !shown {
        return Err(invalid("compact_record_too_large"));
    }
    if bytes(&result) > options.max_bytes {
        return Err(invalid("compact_metadata_too_large"));
    }
    if version
        != store
            .data_version()
            .map_err(|_| HandlerError::SnapshotChanged)?
        || !store
            .source_snapshot_unchanged()
            .map_err(|_| HandlerError::SnapshotChanged)?
    {
        return Err(HandlerError::SnapshotChanged);
    }
    Ok(result)
}
