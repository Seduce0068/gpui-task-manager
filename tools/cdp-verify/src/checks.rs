// SPDX-License-Identifier: AGPL-3.0-or-later
use serde_json::Value;
use std::path::Path;

pub fn json_string(value: &str) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| "\"\"".to_string())
}

pub struct Checker {
    failures: Vec<String>,
}

impl Checker {
    pub fn new() -> Self {
        Self {
            failures: Vec::new(),
        }
    }

    pub fn check(&mut self, condition: bool, message: &str) {
        if !condition {
            self.failures.push(message.to_string());
            println!("  FAIL: {message}");
        }
    }

    pub fn failures(&self) -> &[String] {
        &self.failures
    }

    pub fn passed(&self) -> bool {
        self.failures.is_empty()
    }
}

impl Default for Checker {
    fn default() -> Self {
        Self::new()
    }
}

pub fn print_self_check(script: &str, passed: bool, failures: &[String]) {
    let failures_json = failures
        .iter()
        .map(|failure| json_string(failure))
        .collect::<Vec<_>>()
        .join(", ");
    println!(
        "{{\"script\": {}, \"mode\": \"self-check\", \"passed\": {}, \"failures\": [{}]}}",
        json_string(script),
        passed,
        failures_json
    );
}

pub fn print_checks_result(passed: bool, failures: &[String]) {
    let failures_json = failures
        .iter()
        .map(|failure| json_string(failure))
        .collect::<Vec<_>>()
        .join(", ");
    println!(
        "{{\"failures\": [{}], \"passed\": {}}}",
        failures_json, passed
    );
}

pub fn print_passed_failures(passed: bool, failures: &[String]) {
    let failures_json = failures
        .iter()
        .map(|failure| json_string(failure))
        .collect::<Vec<_>>()
        .join(", ");
    println!(
        "{{\"passed\": {}, \"failures\": [{}]}}",
        passed, failures_json
    );
}

pub fn write_pretty(path: &Path, value: &Value) -> Result<(), String> {
    let text = serde_json::to_string_pretty(value)
        .map_err(|error| format!("JSON serialize failed: {error}"))?;
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)
                .map_err(|error| format!("failed to create {}: {error}", parent.display()))?;
        }
    }
    std::fs::write(path, text)
        .map_err(|error| format!("failed to write {}: {error}", path.display()))
}

pub struct CheckRecords {
    pub checks: Vec<Value>,
}

impl CheckRecords {
    pub fn new() -> Self {
        Self { checks: Vec::new() }
    }

    pub fn record(&mut self, name: &str, condition: bool, detail: &str) {
        let ok = condition;
        self.checks.push(serde_json::json!({
            "name": name,
            "ok": ok,
            "detail": detail,
        }));
        let suffix = if detail.is_empty() {
            String::new()
        } else {
            format!(" — {detail}")
        };
        let label = if ok { "OK" } else { "NG" };
        println!("  [{label}] {name}{suffix}");
    }

    pub fn failed_count(&self) -> usize {
        self.checks
            .iter()
            .filter(|check| check.get("ok").and_then(Value::as_bool) != Some(true))
            .count()
    }
}

impl Default for CheckRecords {
    fn default() -> Self {
        Self::new()
    }
}
