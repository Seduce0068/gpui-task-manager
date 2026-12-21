// SPDX-License-Identifier: AGPL-3.0-or-later
#![forbid(unsafe_code)]

use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::thread::sleep;
use std::time::{Duration, Instant};
use tm_cdp_verify::args::{self, ParsedArgs};
use tm_cdp_verify::cdp::{self, Cdp};
use tm_cdp_verify::checks::{self, json_string, Checker};
use tm_cdp_verify::dom::{
    center_from_rect, element_rect, rect_expr, rect_f64, viewport_size, CANVAS_SELECTOR,
    FILTER_SELECTOR, PROOF_EXPR_WEB,
};
use tm_cdp_verify::layout::{
    centers_to_value, column_centers, theme_button_x, HEADER_Y, THEME_BTN_CENTER_Y,
};
use tm_cdp_verify::net::pick_page_target;
use tm_cdp_verify::proof::{parse_proof_web, proof_get, proof_to_value};
use tm_cdp_verify::time::local_timestamp;

const STORAGE_KEY: &str = "gpui-task-manager.settings";
const REQUIRED_SETTING_KEYS: [&str; 6] = [
    "version",
    "interval_ms",
    "sort",
    "details_visible",
    "tree_view",
    "theme",
];
const RESTORED_SETTINGS_KEYS: [&str; 6] = [
    "version",
    "interval_ms",
    "sort",
    "details_visible",
    "tree_view",
    "theme",
];
const RESTORED_SETTINGS_JSON: &str = "{\"version\": 2, \"interval_ms\": 5000, \"sort\": {\"key\": \"Name\", \"direction\": \"Ascending\"}, \"details_visible\": false, \"tree_view\": true, \"theme\": \"Light\"}";

const HELP: &str = "\
Usage: cdp_verify_settings --self-check
       cdp_verify_settings [--port 9223] [--url http://127.0.0.1:8091/]
                           [--evidence /tmp/settings-evidence.json]

Rust port of web/scripts/cdp_verify_settings.py.";

fn py_list(items: &[&str]) -> String {
    let parts = items
        .iter()
        .map(|item| format!("'{item}'"))
        .collect::<Vec<_>>();
    format!("[{}]", parts.join(", "))
}

fn sorted_keys<'a>(keys: impl Iterator<Item = &'a str>) -> Vec<&'a str> {
    let mut keys = keys.collect::<Vec<_>>();
    keys.sort_unstable();
    keys
}

fn self_check() -> i32 {
    let mut checker = Checker::new();
    checker.check(
        STORAGE_KEY == "gpui-task-manager.settings",
        "localStorage キーが維持されている",
    );
    let has_keys = REQUIRED_SETTING_KEYS
        .iter()
        .all(|key| RESTORED_SETTINGS_KEYS.contains(key));
    let keys_sorted = sorted_keys(RESTORED_SETTINGS_KEYS.iter().copied());
    checker.check(
        has_keys,
        &format!(
            "復元用設定が必須キーを持つ（実際: {}）",
            py_list(&keys_sorted)
        ),
    );
    checker.check(
        RESTORED_SETTINGS_JSON.contains("\"version\": 2"),
        "復元用設定の version が 2",
    );
    checker.check(
        RESTORED_SETTINGS_JSON.contains("\"theme\": \"Light\""),
        "復元用設定の theme が Light",
    );
    checker.check(
        !RESTORED_SETTINGS_JSON.to_lowercase().contains("token"),
        "復元用設定にトークンが含まれない",
    );
    checker.check(
        theme_button_x(1440.0) == 1400.0,
        "テーマボタンの x 座標が計算できる",
    );
    checker.check(
        theme_button_x(1000.0) == 960.0,
        "テーマボタンの x 座標が幅に追従する",
    );
    checker.check(
        THEME_BTN_CENTER_Y == 38.0,
        "テーマボタンの y 座標がヘッダー内",
    );
    checker.check(
        proof_get(&parse_proof_web(Some("theme=light;rows=3")), "theme") == Some("light"),
        "共有 parse_proof を web/scripts から import できる",
    );
    let centers = column_centers(1440.0);
    checker.check(
        centers.contains_key("name") && centers.contains_key("cpu"),
        "共有 column_centers を web/scripts から import できる",
    );
    let rect = json!({"left": 100.0, "top": 0.0, "width": 56.0, "height": 36.0});
    checker.check(
        center_from_rect(Some(&rect)) == Ok(Some((128.0, 18.0))),
        "共有 center_from_rect で DOM rect から座標を取得できる",
    );
    checker.check(
        CANVAS_SELECTOR == "canvas" && FILTER_SELECTOR == "textarea",
        "共有 DOM セレクタが維持されている",
    );
    checker.check(
        rect_expr(CANVAS_SELECTOR).contains("getBoundingClientRect"),
        "共有 rect 取得式が DOM 座標を使う",
    );

    let passed = checker.passed();
    checks::print_self_check("cdp_verify_settings.py", passed, checker.failures());
    if passed {
        0
    } else {
        1
    }
}

fn wait_for_proof(cdp: &mut Cdp, timeout: f64) -> Result<BTreeMap<String, String>, String> {
    let deadline = Instant::now() + Duration::from_secs_f64(timeout);
    while Instant::now() < deadline {
        let env = cdp.evaluate(PROOF_EXPR_WEB)?;
        if env.is_object() {
            let proof = parse_proof_web(env.get("proof").and_then(Value::as_str));
            if proof.contains_key("rows") {
                return Ok(proof);
            }
        }
        sleep(Duration::from_millis(400));
    }
    Ok(BTreeMap::new())
}

fn push_step(evidence: &mut Value, step: Value) {
    if let Some(array) = evidence.get_mut("steps").and_then(Value::as_array_mut) {
        array.push(step);
    }
}

fn parse_saved(raw: &Value, error_prefix: &str, checker: &mut Checker) -> Map<String, Value> {
    if let Some(text) = raw.as_str().filter(|text| !text.is_empty()) {
        match serde_json::from_str::<Value>(text) {
            Ok(Value::Object(map)) => map,
            Ok(_) => {
                checker.check(
                    false,
                    &format!("{error_prefix}が JSON オブジェクトではない"),
                );
                Map::new()
            }
            Err(error) => {
                checker.check(false, &format!("{error_prefix}が JSON ではない: {error}"));
                Map::new()
            }
        }
    } else {
        Map::new()
    }
}

fn saved_keys_sorted(map: &Map<String, Value>) -> Vec<&str> {
    sorted_keys(map.keys().map(String::as_str))
}

fn summarize_saved(map: &Map<String, Value>) -> String {
    serde_json::to_string(map)
        .unwrap_or_default()
        .to_lowercase()
}

fn run(args: ParsedArgs) -> Result<i32, String> {
    let port = args.parse_u16("port", "9223")?;
    let url = args.value("url", "http://127.0.0.1:8091/");
    let evidence_path_text = args.value("evidence", "/tmp/settings-evidence.json");

    let mut cdp = Cdp::connect(&pick_page_target(port)?)?;
    cdp.call_no_params("Page.enable")?;
    cdp.call_no_params("Runtime.enable")?;

    let mut evidence = json!({
        "url": url,
        "started_at": local_timestamp(),
        "steps": [],
    });
    let mut checker = Checker::new();

    cdp.call("Page.navigate", json!({"url": "about:blank"}))?;
    sleep(Duration::from_millis(500));
    cdp.call("Page.navigate", json!({"url": url}))?;
    sleep(Duration::from_secs(1));
    cdp.evaluate(&format!(
        "localStorage.removeItem({});",
        json_string(STORAGE_KEY)
    ))?;
    cdp.call("Page.reload", json!({"ignoreCache": true}))?;
    let proof = wait_for_proof(&mut cdp, 20.0)?;
    checker.check(!proof.is_empty(), "状態フックが取得できる");
    let actual_theme = proof_get(&proof, "theme").unwrap_or("None");
    checker.check(
        proof_get(&proof, "theme") == Some("dark"),
        &format!("既定テーマが dark（実際: {actual_theme}）"),
    );
    push_step(
        &mut evidence,
        json!({"step": "fresh", "proof": proof_to_value(&proof)}),
    );

    let (viewport_width, viewport_height) = viewport_size(&mut cdp)?;
    checker.check(
        viewport_width > 0.0 && viewport_height > 0.0,
        "viewport サイズを DOM から取得できる",
    );
    let canvas_rect = element_rect(&mut cdp, CANVAS_SELECTOR)?;
    let ox = rect_f64(&canvas_rect, "left")?;
    let oy = rect_f64(&canvas_rect, "top")?;
    let centers = column_centers(viewport_width);
    evidence["layout"] = json!({
        "column_centers": centers_to_value(&centers),
        "header_y": HEADER_Y,
        "dom_geometry": {
            "viewport": {"width": viewport_width, "height": viewport_height},
            "canvas_rect": canvas_rect,
            "hook_vw": proof.get("vw").map(|value| json!(value)).unwrap_or(Value::Null),
        },
    });
    let cpu_x = *centers
        .get("cpu")
        .ok_or_else(|| "cpu column center missing".to_string())?;
    cdp::click(&mut cdp, ox + cpu_x, oy + HEADER_Y)?;
    sleep(Duration::from_millis(1200));
    let raw = cdp.evaluate(&format!(
        "localStorage.getItem({})",
        json_string(STORAGE_KEY)
    ))?;
    push_step(
        &mut evidence,
        json!({"step": "saved", "stored": raw.clone()}),
    );
    let saved_present = raw.as_str().map(|text| !text.is_empty()).unwrap_or(false);
    checker.check(saved_present, "列クリックで設定が保存される");
    let saved = parse_saved(&raw, "保存された設定", &mut checker);
    let saved_has_required = REQUIRED_SETTING_KEYS
        .iter()
        .all(|key| saved.contains_key(*key));
    let saved_keys = saved_keys_sorted(&saved);
    checker.check(
        saved_has_required,
        &format!("必須キーが保存される（実際: {}）", py_list(&saved_keys)),
    );
    checker.check(
        !summarize_saved(&saved).contains("token"),
        "トークンが保存されていない",
    );
    let saved_theme = saved.get("theme").and_then(Value::as_str).unwrap_or("None");
    checker.check(
        saved.get("theme").and_then(Value::as_str) == Some("Dark"),
        &format!("保存されたテーマが Dark（実際: {saved_theme}）"),
    );
    push_step(
        &mut evidence,
        json!({"step": "saved_parsed", "settings": Value::Object(saved)}),
    );

    cdp.evaluate(&format!(
        "localStorage.setItem({}, {});",
        json_string(STORAGE_KEY),
        json_string(RESTORED_SETTINGS_JSON)
    ))?;
    cdp.call("Page.reload", json!({"ignoreCache": true}))?;
    let proof = wait_for_proof(&mut cdp, 20.0)?;
    push_step(
        &mut evidence,
        json!({"step": "restored", "proof": proof_to_value(&proof)}),
    );
    let actual_sort = proof_get(&proof, "sort").unwrap_or("None");
    checker.check(
        proof_get(&proof, "sort") == Some("名前"),
        &format!("ソート列が復元される（実際: {actual_sort}）"),
    );
    let actual_dir = proof_get(&proof, "dir").unwrap_or("None");
    checker.check(
        proof_get(&proof, "dir") == Some("asc"),
        &format!("ソート方向が復元される（実際: {actual_dir}）"),
    );
    let actual_restored_theme = proof_get(&proof, "theme").unwrap_or("None");
    checker.check(
        proof_get(&proof, "theme") == Some("light"),
        &format!("テーマが復元される（実際: {actual_restored_theme}）"),
    );
    let actual_interval = proof_get(&proof, "interval").unwrap_or("None");
    checker.check(
        proof_get(&proof, "interval") == Some("5000"),
        &format!("更新間隔が復元される（実際: {actual_interval}）"),
    );

    let theme_x = ox + theme_button_x(viewport_width);
    let theme_y = oy + THEME_BTN_CENTER_Y;
    for (expected, stored) in [("dark", "Dark"), ("light", "Light")] {
        cdp::click(&mut cdp, theme_x, theme_y)?;
        sleep(Duration::from_millis(800));
        let proof = wait_for_proof(&mut cdp, 20.0)?;
        push_step(
            &mut evidence,
            json!({"step": format!("toggled_{expected}"), "proof": proof_to_value(&proof)}),
        );
        let actual = proof_get(&proof, "theme").unwrap_or("None");
        checker.check(
            proof_get(&proof, "theme") == Some(expected),
            &format!("切替ボタンで theme={expected}（実際: {actual}）"),
        );
        let raw = cdp.evaluate(&format!(
            "localStorage.getItem({})",
            json_string(STORAGE_KEY)
        ))?;
        let current = parse_saved(&raw, "切替後の設定", &mut checker);
        let current_theme = current
            .get("theme")
            .and_then(Value::as_str)
            .unwrap_or("None");
        checker.check(
            current.get("theme").and_then(Value::as_str) == Some(stored),
            &format!("切替後の保存テーマが {stored}（実際: {current_theme}）"),
        );
    }

    evidence["failures"] = json!(checker.failures());
    evidence["passed"] = json!(checker.passed());
    evidence["finished_at"] = json!(local_timestamp());
    let path = std::path::PathBuf::from(evidence_path_text);
    checks::write_pretty(&path, &evidence)?;
    println!("evidence: {}", path.display());
    checks::print_passed_failures(checker.passed(), checker.failures());
    cdp.close();
    Ok(if checker.passed() { 0 } else { 1 })
}

fn main() {
    let parsed = match args::parse(&["port", "url", "evidence"], &["self-check", "help"]) {
        Ok(value) => value,
        Err(error) => {
            eprintln!("error: {error}");
            std::process::exit(2);
        }
    };
    if parsed.flag("help") {
        println!("{HELP}");
        return;
    }
    if parsed.flag("self-check") {
        std::process::exit(self_check());
    }
    match run(parsed) {
        Ok(code) => std::process::exit(code),
        Err(error) => {
            eprintln!("error: {error}");
            std::process::exit(1);
        }
    }
}
