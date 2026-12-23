// SPDX-License-Identifier: AGPL-3.0-or-later
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;

pub fn parse_proof_web(proof: Option<&str>) -> BTreeMap<String, String> {
    let mut fields = BTreeMap::new();
    let Some(proof) = proof else {
        return fields;
    };
    for part in proof.split(';') {
        if part.is_empty() {
            continue;
        }
        if let Some((key, value)) = part.split_once('=') {
            fields.insert(key.to_string(), value.to_string());
        }
    }
    fields
}

pub fn parse_proof_ime(proof: Option<&str>) -> BTreeMap<String, String> {
    let mut fields = BTreeMap::new();
    let Some(proof) = proof else {
        return fields;
    };
    for part in proof.split(';') {
        if part.is_empty() {
            continue;
        }
        let (key, value) = match part.split_once('=') {
            Some((key, value)) => (key, value),
            None => (part, ""),
        };
        fields.insert(key.to_string(), value.to_string());
    }
    fields
}

pub fn proof_to_value(proof: &BTreeMap<String, String>) -> Value {
    let mut map = Map::new();
    for (key, value) in proof {
        map.insert(key.clone(), Value::String(value.clone()));
    }
    Value::Object(map)
}

pub fn proof_get<'a>(proof: &'a BTreeMap<String, String>, key: &str) -> Option<&'a str> {
    proof.get(key).map(String::as_str)
}

pub fn proof_int(proof: &BTreeMap<String, String>, key: &str, default: i64) -> Result<i64, String> {
    match proof.get(key) {
        Some(text) => text
            .parse::<i64>()
            .map_err(|_| format!("invalid proof integer for {key}: {text}")),
        None => Ok(default),
    }
}

fn value_key(value: Option<&Value>) -> String {
    match value {
        None => String::new(),
        Some(Value::String(text)) => format!("s:{text}"),
        Some(Value::Null) => "null".to_string(),
        Some(other) => format!("v:{other}"),
    }
}

pub fn collect_network(events: &[Value]) -> Value {
    let mut extra_headers: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for event in events {
        if event.get("method").and_then(Value::as_str) != Some("Network.requestWillBeSentExtraInfo")
        {
            continue;
        }
        let params = event.get("params").cloned().unwrap_or_else(|| json!({}));
        let request_id = value_key(params.get("requestId"));
        let mut headers = Vec::new();
        if let Some(object) = params.get("headers").and_then(Value::as_object) {
            for name in object.keys() {
                headers.push(name.to_lowercase());
            }
        }
        extra_headers.insert(request_id, headers);
    }

    let mut requests = Vec::new();
    for event in events {
        if event.get("method").and_then(Value::as_str) != Some("Network.requestWillBeSent") {
            continue;
        }
        let params = event.get("params").cloned().unwrap_or_else(|| json!({}));
        let request = params.get("request").cloned().unwrap_or_else(|| json!({}));
        let url = request
            .get("url")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if !url.contains("/api/v1/snapshot") {
            continue;
        }
        let request_id = value_key(params.get("requestId"));
        let headers = extra_headers.get(&request_id).cloned().unwrap_or_default();
        requests.push(json!({
            "method": request.get("method").cloned().unwrap_or(Value::Null),
            "url": url,
            "has_authorization_header": headers.iter().any(|name| name == "authorization"),
        }));
    }
    let preflight_count = requests
        .iter()
        .filter(|request| request.get("method").and_then(Value::as_str) == Some("OPTIONS"))
        .count();
    let get_count = requests
        .iter()
        .filter(|request| request.get("method").and_then(Value::as_str) == Some("GET"))
        .count();
    let token_in_url = requests.iter().any(|request| {
        request
            .get("url")
            .and_then(Value::as_str)
            .unwrap_or("")
            .contains("token=")
    });
    let authorized = requests.iter().any(|request| {
        request
            .get("has_authorization_header")
            .and_then(Value::as_bool)
            == Some(true)
    });
    json!({
        "snapshot_requests": requests,
        "preflight_count": preflight_count,
        "get_count": get_count,
        "token_in_url": token_in_url,
        "authorization_header_seen": authorized,
    })
}
