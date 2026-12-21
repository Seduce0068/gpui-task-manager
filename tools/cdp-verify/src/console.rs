// SPDX-License-Identifier: AGPL-3.0-or-later
use serde_json::{json, Value};

fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64().map(|v| v != 0.0).unwrap_or(false),
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(map) => !map.is_empty(),
    }
}

pub fn py_repr(value: &Value) -> String {
    match value {
        Value::String(text) => format!("'{}'", text.replace('\\', "\\\\").replace('\'', "\\'")),
        other => py_str(other),
    }
}

pub fn py_str(value: &Value) -> String {
    match value {
        Value::Null => "None".to_string(),
        Value::Bool(flag) => {
            if *flag {
                "True".to_string()
            } else {
                "False".to_string()
            }
        }
        Value::String(text) => text.clone(),
        Value::Number(number) => number.to_string(),
        Value::Array(items) => {
            let parts = items.iter().map(py_repr).collect::<Vec<_>>();
            format!("[{}]", parts.join(", "))
        }
        Value::Object(map) => {
            let parts = map
                .iter()
                .map(|(key, value)| format!("'{}': {}", key, py_repr(value)))
                .collect::<Vec<_>>();
            format!("{{{}}}", parts.join(", "))
        }
    }
}

fn empty_object() -> Value {
    json!({})
}

pub fn console_texts(events: &[Value], include_timestamp: bool) -> Vec<Value> {
    let mut messages = Vec::new();
    for event in events {
        let method = event.get("method").and_then(Value::as_str);
        let params = event.get("params").cloned().unwrap_or_else(empty_object);
        match method {
            Some("Runtime.consoleAPICalled") => {
                let mut args = Vec::new();
                if let Some(items) = params.get("args").and_then(Value::as_array) {
                    for arg in items {
                        let value = match arg.get("value") {
                            Some(Value::Null) | None => {
                                let description = arg
                                    .get("description")
                                    .filter(|value| truthy(value))
                                    .or_else(|| arg.get("type").filter(|value| truthy(value)));
                                description.cloned().unwrap_or(Value::Null)
                            }
                            Some(value) => value.clone(),
                        };
                        args.push(py_str(&value));
                    }
                }
                let mut message = json!({
                    "source": "console",
                    "type": params.get("type").cloned().unwrap_or(Value::Null),
                    "text": args.join(" "),
                });
                if include_timestamp {
                    message["timestamp"] = params.get("timestamp").cloned().unwrap_or(Value::Null);
                }
                messages.push(message);
            }
            Some("Log.entryAdded") => {
                let entry = params.get("entry").cloned().unwrap_or_else(empty_object);
                let source = py_str(entry.get("source").unwrap_or(&Value::Null));
                let text = py_str(entry.get("text").unwrap_or(&Value::Null));
                let mut message = json!({
                    "source": "log",
                    "type": entry.get("level").cloned().unwrap_or(Value::Null),
                    "text": format!("[{source}] {text}"),
                });
                if include_timestamp {
                    message["timestamp"] = entry.get("timestamp").cloned().unwrap_or(Value::Null);
                }
                messages.push(message);
            }
            Some("Runtime.exceptionThrown") => {
                let details = params
                    .get("exceptionDetails")
                    .cloned()
                    .unwrap_or_else(empty_object);
                let exception = details
                    .get("exception")
                    .cloned()
                    .unwrap_or_else(empty_object);
                let text = match exception.get("description").filter(|value| truthy(value)) {
                    Some(description) => description.clone(),
                    None => details.get("text").cloned().unwrap_or(Value::Null),
                };
                let mut message = json!({
                    "source": "exception",
                    "type": "error",
                    "text": text,
                });
                if include_timestamp {
                    message["timestamp"] = details.get("timestamp").cloned().unwrap_or(Value::Null);
                }
                messages.push(message);
            }
            _ => {}
        }
    }
    messages
}
