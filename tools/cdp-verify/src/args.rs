// SPDX-License-Identifier: AGPL-3.0-or-later
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

pub struct ParsedArgs {
    values: BTreeMap<String, String>,
    flags: BTreeSet<String>,
}

impl ParsedArgs {
    pub fn flag(&self, name: &str) -> bool {
        self.flags.contains(name)
    }

    pub fn value(&self, name: &str, default: &str) -> String {
        self.values
            .get(name)
            .cloned()
            .unwrap_or_else(|| default.to_string())
    }

    pub fn parse_u16(&self, name: &str, default: &str) -> Result<u16, String> {
        self.value(name, default)
            .parse::<u16>()
            .map_err(|_| format!("argument --{name}: invalid integer value"))
    }

    pub fn parse_f64(&self, name: &str, default: &str) -> Result<f64, String> {
        self.value(name, default)
            .parse::<f64>()
            .map_err(|_| format!("argument --{name}: invalid float value"))
    }
}

pub fn parse(value_keys: &[&str], flag_keys: &[&str]) -> Result<ParsedArgs, String> {
    let mut values = BTreeMap::new();
    let mut flags = BTreeSet::new();
    let mut iter = std::env::args().skip(1);
    while let Some(arg) = iter.next() {
        if arg == "-h" || arg == "--help" {
            flags.insert("help".to_string());
            continue;
        }
        let Some(body) = arg.strip_prefix("--") else {
            return Err(format!("unrecognized arguments: {arg}"));
        };
        let (name, inline) = match body.split_once('=') {
            Some((name, value)) => (name, Some(value.to_string())),
            None => (body, None),
        };
        if flag_keys.contains(&name) {
            if inline.is_some() {
                return Err(format!("argument --{name}: ignored explicit argument"));
            }
            flags.insert(name.to_string());
            continue;
        }
        if value_keys.contains(&name) {
            let value = match inline {
                Some(value) => value,
                None => iter
                    .next()
                    .ok_or_else(|| format!("argument --{name}: expected one argument"))?,
            };
            values.insert(name.to_string(), value);
            continue;
        }
        return Err(format!("unrecognized arguments: {arg}"));
    }
    Ok(ParsedArgs { values, flags })
}

pub fn absolute_path(value: &str) -> Result<PathBuf, String> {
    std::path::absolute(value).map_err(|error| format!("failed to resolve path {value}: {error}"))
}
