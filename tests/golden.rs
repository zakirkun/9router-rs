//! Golden-fixture parity tests: replay every case in `tests/golden/cases`
//! through the Rust translators and compare with the reference (JavaScript)
//! output recorded in `tests/golden/expected` by `scripts/parity/gen_golden.mjs`.
//!
//! Volatile values (generated ids, timestamps) are normalised on both sides.
//! Set `GOLDEN_FILTER=<substring>` to run a subset.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use indexmap::IndexMap;
use ninerouter::formats::Format;
use ninerouter::secret::Secret;
use ninerouter::translator::{self, RequestCtx, StreamState, TranslateRequestArgs};
use ninerouter::types::Credentials;
use regex::Regex;
use serde_json::{json, Map, Value};
use std::fs;
use std::path::Path;

fn fmt(v: &Value, key: &str) -> Format {
    v[key]
        .as_str()
        .unwrap_or("openai")
        .parse()
        .expect("valid format")
}

const VOLATILE_NUMERIC_KEYS: &[&str] = &["created", "created_at", "createTime", "completed_at"];

fn id_regex() -> Regex {
    Regex::new(
        r"^(chatcmpl|msg|resp|call|toolu|fc|ctc|rs|item|req|agent|tool|reasoning|msg_item|r)[-_][A-Za-z0-9_\-.]+$",
    )
    .unwrap()
}

fn normalize(v: &mut Value, key: Option<&str>, re: &Regex) {
    match v {
        Value::Object(map) => {
            for (k, child) in map.iter_mut() {
                normalize(child, Some(k), re);
            }
        }
        Value::Array(items) => {
            for item in items {
                normalize(item, key, re);
            }
        }
        Value::Number(_) if key.is_some_and(|k| VOLATILE_NUMERIC_KEYS.contains(&k)) => {
            *v = json!(0)
        }
        Value::String(s) => {
            if re.is_match(s) {
                let prefix: String = s.chars().take_while(|c| *c != '_' && *c != '-').collect();
                *s = format!("<ID:{prefix}>");
            } else if key
                .is_some_and(|k| k == "id" || k == "responseId" || k == "call_id" || k == "item_id")
            {
                *s = "<ID>".into();
            } else if key == Some("created_at") || key == Some("createTime") {
                *s = "<TS>".into();
            }
        }
        _ => {}
    }
}

fn credentials_from(case: &Value) -> Option<Credentials> {
    let c = case.get("credentials")?;
    let mut creds = Credentials::default();
    if let Some(k) = c.get("apiKey").and_then(Value::as_str) {
        creds.api_key = Some(Secret::new(k));
    }
    if let Some(k) = c.get("accessToken").and_then(Value::as_str) {
        creds.access_token = Some(Secret::new(k));
    }
    if let Some(Value::Object(m)) = c.get("providerSpecificData") {
        creds.provider_specific_data = m.clone();
    }
    if let Some(Value::Object(m)) = c.get("rawHeaders") {
        creds.raw_headers = m
            .iter()
            .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
            .collect();
    }
    Some(creds)
}

fn run_request(case: &Value) -> Value {
    let mut creds = credentials_from(case);
    let provider = case
        .get("provider")
        .and_then(Value::as_str)
        .map(str::to_string);
    let strip: Vec<String> = case
        .get("stripList")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|s| s.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    let mut ctx = RequestCtx::new(provider.as_deref());
    ctx.credentials = creds.as_mut();
    ctx.connection_id = case.get("connectionId").and_then(Value::as_str);
    ctx.client_tool = case.get("clientTool").and_then(Value::as_str);
    let args = TranslateRequestArgs {
        source: fmt(case, "source"),
        target: fmt(case, "target"),
        model: case["model"].as_str().unwrap_or(""),
        stream: case.get("stream").and_then(Value::as_bool).unwrap_or(true),
        strip_list: &strip,
        ctx,
    };
    match translator::translate_request(case["body"].clone(), args) {
        Ok(out) => json!({
            "body": out.body,
            "toolNameMap": out.tool_name_map.map(|m| Value::Object(m.into_iter().map(|(k, v)| (k, Value::String(v))).collect::<Map<_, _>>())).unwrap_or(Value::Null),
            "customToolNames": out.custom_tool_names,
        }),
        Err(e) => json!({ "error": e.to_string() }),
    }
}

fn run_response(case: &Value) -> Value {
    let source = fmt(case, "source");
    let target = fmt(case, "target");
    let mut state = StreamState::new(source);
    state.provider = case
        .get("provider")
        .and_then(Value::as_str)
        .map(str::to_string);
    state.model = case
        .get("model")
        .and_then(Value::as_str)
        .map(str::to_string);
    state.target_format = Some(target);
    if let Some(Value::Object(m)) = case.get("toolNameMap") {
        state.tool_name_map = Some(
            m.iter()
                .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
                .collect::<IndexMap<_, _>>(),
        );
    }
    if let Some(Value::Array(names)) = case.get("customToolNames") {
        state.custom_tool_names = names
            .iter()
            .filter_map(|s| s.as_str().map(str::to_string))
            .collect();
    }
    let mut outputs = Vec::new();
    for chunk in case["chunks"].as_array().cloned().unwrap_or_default() {
        let out: Vec<Value> =
            translator::translate_response(target, source, Some(chunk), &mut state)
                .into_iter()
                .filter(|v| !v.is_null())
                .collect();
        outputs.push(Value::Array(out));
    }
    if case.get("flush").and_then(Value::as_bool) != Some(false) {
        let out: Vec<Value> = translator::translate_response(target, source, None, &mut state)
            .into_iter()
            .filter(|v| !v.is_null())
            .collect();
        outputs.push(Value::Array(out));
    }
    json!({ "outputs": outputs })
}

fn run_nonstream(case: &Value) -> Value {
    let custom: Option<Vec<String>> =
        case.get("customToolNames")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|s| s.as_str().map(str::to_string))
                    .collect()
            });
    let out = ninerouter::handlers::non_stream::translate_non_streaming_response(
        case["body"].clone(),
        fmt(case, "target"),
        fmt(case, "source"),
        custom.as_deref(),
    );
    json!({ "body": out })
}

#[test]
fn golden_parity() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden");
    let filter = std::env::var("GOLDEN_FILTER").unwrap_or_default();
    let re = id_regex();
    let mut entries: Vec<_> = fs::read_dir(root.join("cases"))
        .unwrap()
        .flatten()
        .collect();
    entries.sort_by_key(|e| e.file_name());
    let mut failures = Vec::new();
    let mut ran = 0;
    for entry in entries {
        let name = entry.file_name().to_string_lossy().to_string();
        if !name.ends_with(".json") || (!filter.is_empty() && !name.contains(&filter)) {
            continue;
        }
        let case: Value = serde_json::from_str(&fs::read_to_string(entry.path()).unwrap()).unwrap();
        let expected_path = root.join("expected").join(&name);
        let Ok(expected_raw) = fs::read_to_string(&expected_path) else {
            failures.push(format!(
                "{name}: missing expected file (run scripts/parity/gen_golden.mjs)"
            ));
            continue;
        };
        let mut expected: Value = serde_json::from_str(&expected_raw).unwrap();
        let mut actual = match case["kind"].as_str() {
            Some("request") => run_request(&case),
            Some("response") => run_response(&case),
            Some("nonstream") => run_nonstream(&case),
            other => panic!("{name}: unknown kind {other:?}"),
        };
        normalize(&mut expected, None, &re);
        normalize(&mut actual, None, &re);
        ran += 1;
        if expected != actual {
            failures.push(format!(
                "{name}:\n  expected: {}\n  actual:   {}",
                serde_json::to_string(&expected).unwrap(),
                serde_json::to_string(&actual).unwrap()
            ));
        }
    }
    assert!(ran > 0 || !filter.is_empty(), "no golden cases found");
    assert!(
        failures.is_empty(),
        "{} golden case(s) differ:\n{}",
        failures.len(),
        failures.join("\n\n")
    );
}
