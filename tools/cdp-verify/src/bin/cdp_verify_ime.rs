// SPDX-License-Identifier: AGPL-3.0-or-later
#![forbid(unsafe_code)]

use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::thread::sleep;
use std::time::Duration;
use tm_cdp_verify::args::{self, ParsedArgs};
use tm_cdp_verify::cdp::{self, Cdp};
use tm_cdp_verify::checks::{self, CheckRecords, Checker};
use tm_cdp_verify::console::{py_repr, py_str};
use tm_cdp_verify::dom::{
    center_from_rect, element_rect, rect_expr, CANVAS_SELECTOR, FILTER_SELECTOR, PROOF_EXPR_IME,
};
use tm_cdp_verify::layout::{filter_crop, FILTER_H, FILTER_W, FILTER_X, ROOT_PAD, TOOLBAR_TOP};
use tm_cdp_verify::net::pick_page_target;
use tm_cdp_verify::process::{start_chrome, StaticServer};
use tm_cdp_verify::proof::{parse_proof_ime, proof_get, proof_int, proof_to_value};

const HELP: &str = "\
Usage: cdp_verify_ime --self-check
       cdp_verify_ime [--dist work/gpui-task-manager/web/dist]
                      [--out work/gpui-task-manager/notes/assets]
                      [--prefix ime] [--http-port 8091] [--cdp-port 9223]
                      [--evidence /tmp/ime-evidence.json]

Rust port of web/scripts/cdp_verify_ime.py.";

fn self_check() -> i32 {
    let mut checker = Checker::new();
    let parsed = parse_proof_ime(Some("tick=2;filter=fire;ime_composing=1;ime_marked=0:4"));
    checker.check(proof_get(&parsed, "tick") == Some("2"), "tick が解析できる");
    checker.check(
        proof_get(&parsed, "ime_composing") == Some("1"),
        "変換中フラグが解析できる",
    );
    checker.check(
        proof_get(&parsed, "ime_marked") == Some("0:4"),
        "marked range が解析できる",
    );
    checker.check(parse_proof_ime(None).is_empty(), "空のフックは空辞書");
    checker.check(
        TOOLBAR_TOP == 348.0,
        "ツールバー上端がレイアウト定数と一致する",
    );
    checker.check(
        FILTER_X == ROOT_PAD,
        "絞り込み欄の x がルート余白と一致する",
    );
    checker.check(FILTER_W > 0.0 && FILTER_H > 0.0, "絞り込み欄のサイズが正");
    checker.check(
        PROOF_EXPR_IME.contains("data-gpui-proof")
            && PROOF_EXPR_IME.contains("textarea")
            && PROOF_EXPR_IME.contains("activeElement"),
        "IME 状態フック式が維持されている",
    );

    let rect = json!({
        "left": 12.0, "top": 348.0, "width": 340.0, "height": 30.0,
        "right": 352.0, "bottom": 378.0,
    });
    checker.check(
        center_from_rect(Some(&rect)) == Ok(Some((182.0, 363.0))),
        "rect から中心座標が計算できる",
    );
    checker.check(
        center_from_rect(None) == Ok(None),
        "要素が無い場合は None になる",
    );
    let expected_crop = json!({
        "x": 4.0, "y": 340.0, "width": 356.0, "height": 46.0, "scale": 3,
    });
    checker.check(
        filter_crop(&rect) == Ok(expected_crop),
        "DOM rect から証拠 clip が計算できる",
    );
    checker.check(
        CANVAS_SELECTOR == "canvas" && FILTER_SELECTOR == "textarea",
        "DOM セレクタが維持されている",
    );
    checker.check(
        rect_expr(FILTER_SELECTOR).contains("getBoundingClientRect"),
        "getBoundingClientRect で DOM 座標を取得する",
    );

    let passed = checker.passed();
    checks::print_self_check("cdp_verify_ime.py", passed, checker.failures());
    if passed {
        0
    } else {
        1
    }
}

fn state(cdp: &mut Cdp) -> Result<(Value, BTreeMap<String, String>), String> {
    let raw = cdp.evaluate(PROOF_EXPR_IME)?;
    let fields = if raw.is_object() {
        parse_proof_ime(raw.get("proof").and_then(Value::as_str))
    } else {
        BTreeMap::new()
    };
    Ok((raw, fields))
}

fn key(cdp: &mut Cdp, name: &str, code: &str, vk: u32, text: Option<&str>) -> Result<(), String> {
    let mut down = json!({
        "type": "keyDown",
        "key": name,
        "code": code,
        "windowsVirtualKeyCode": vk,
        "nativeVirtualKeyCode": vk,
    });
    if let Some(text) = text {
        down["text"] = json!(text);
        down["unmodifiedText"] = json!(text);
    }
    cdp.call("Input.dispatchKeyEvent", down)?;
    cdp.call(
        "Input.dispatchKeyEvent",
        json!({
            "type": "keyUp",
            "key": name,
            "code": code,
            "windowsVirtualKeyCode": vk,
            "nativeVirtualKeyCode": vk,
        }),
    )?;
    sleep(Duration::from_millis(200));
    Ok(())
}

fn type_ascii(cdp: &mut Cdp, text: &str) -> Result<(), String> {
    for character in text.chars() {
        let upper = character.to_uppercase().next().unwrap_or(character);
        key(
            cdp,
            &character.to_string(),
            &format!("Key{upper}"),
            upper as u32,
            Some(&character.to_string()),
        )?;
    }
    Ok(())
}

fn ime_compose(cdp: &mut Cdp, text: &str, replace_len: usize) -> Result<(), String> {
    let length = text.chars().count();
    cdp.call(
        "Input.imeSetComposition",
        json!({
            "text": text,
            "selectionStart": length,
            "selectionEnd": length,
            "replacementStart": 0,
            "replacementEnd": replace_len,
        }),
    )?;
    sleep(Duration::from_millis(350));
    Ok(())
}

fn ime_commit(cdp: &mut Cdp, text: &str) -> Result<(), String> {
    cdp.call("Input.insertText", json!({"text": text}))?;
    sleep(Duration::from_millis(500));
    Ok(())
}

fn field_or_empty<'a>(proof: &'a BTreeMap<String, String>, key: &str) -> &'a str {
    proof_get(proof, key).unwrap_or("")
}

fn step_with_state(step: &str, raw: &Value, proof: &BTreeMap<String, String>) -> Value {
    json!({
        "step": step,
        "raw": raw,
        "proof": proof_to_value(proof),
    })
}

fn execute(
    cdp: &mut Cdp,
    http_port: u16,
    out: &Path,
    prefix: &str,
    evidence_path: &Path,
    browser_version: &str,
) -> Result<i32, String> {
    let mut records = CheckRecords::new();
    let mut steps: Vec<Value> = Vec::new();

    cdp.call_no_params("Page.enable")?;
    cdp.call_no_params("Runtime.enable")?;
    cdp.call_no_params("Log.enable")?;
    cdp.call(
        "Page.navigate",
        json!({"url": format!("http://127.0.0.1:{http_port}/")}),
    )?;

    let mut baseline: Option<(Value, BTreeMap<String, String>)> = None;
    for _ in 0..120 {
        sleep(Duration::from_millis(500));
        let (raw, proof) = state(cdp)?;
        if let Some(tick_text) = proof_get(&proof, "tick") {
            if !tick_text.is_empty() {
                let tick = tick_text
                    .parse::<i64>()
                    .map_err(|_| format!("invalid proof integer for tick: {tick_text}"))?;
                if tick >= 2 {
                    baseline = Some((raw, proof));
                    break;
                }
            }
        }
    }
    let Some((raw, proof)) = baseline else {
        return Err("アプリが描画されませんでした".to_string());
    };
    let baseline_rows = proof_int(&proof, "rows", 0)?;
    println!(
        "  initial proof: {}",
        py_str(raw.get("proof").unwrap_or(&Value::Null))
    );
    println!(
        "  activeElement: {} / textarea: {}",
        py_str(raw.get("activeElement").unwrap_or(&Value::Null)),
        py_str(raw.get("textarea").unwrap_or(&Value::Null))
    );

    cdp::screenshot(
        cdp,
        &out.join(format!("{prefix}-01-initial.png")),
        None,
        true,
    )?;
    steps.push(step_with_state("initial", &raw, &proof));
    let textarea = raw.get("textarea").cloned().unwrap_or(Value::Null);
    let textarea_value = textarea
        .get("value")
        .map(py_repr)
        .unwrap_or_else(|| "None".to_string());
    records.record(
        "隠し textarea（IME ミラー）が存在する",
        raw.get("textarea")
            .map(|value| !value.is_null())
            .unwrap_or(false),
        &format!("value={textarea_value}"),
    );
    let focused = textarea.get("focused").and_then(Value::as_bool) == Some(true);
    records.record(
        "IME ミラーがフォーカスされている（IME 入力の受け口）",
        focused,
        &format!(
            "activeElement={}",
            py_str(raw.get("activeElement").unwrap_or(&Value::Null))
        ),
    );
    records.record(
        "初期状態は変換中でない",
        proof_get(&proof, "ime_composing") == Some("0"),
        "",
    );
    records.record(
        "初期状態のフィルタは空",
        proof_get(&proof, "filter") == Some(""),
        "",
    );

    println!("\n[1] ASCII 入力 'fire'");
    type_ascii(cdp, "fire")?;
    sleep(Duration::from_millis(400));
    let (raw, proof) = state(cdp)?;
    cdp::screenshot(
        cdp,
        &out.join(format!("{prefix}-02-ascii-fire.png")),
        None,
        true,
    )?;
    steps.push(step_with_state("ascii-fire", &raw, &proof));
    records.record(
        "ASCII 入力が絞り込みへ反映される",
        proof_get(&proof, "filter") == Some("fire"),
        field_or_empty(&proof, "filter"),
    );
    records.record(
        "ASCII 入力で一覧が絞り込まれる",
        proof_int(&proof, "rows", 0)? < baseline_rows,
        "",
    );
    records.record(
        "ASCII 入力は変換中ではない",
        proof_get(&proof, "ime_composing") == Some("0"),
        "",
    );

    println!("\n[2] Backspace");
    key(cdp, "Backspace", "Backspace", 8, None)?;
    sleep(Duration::from_millis(400));
    let (raw, proof) = state(cdp)?;
    cdp::screenshot(
        cdp,
        &out.join(format!("{prefix}-03-backspace.png")),
        None,
        true,
    )?;
    steps.push(step_with_state("backspace", &raw, &proof));
    records.record(
        "Backspace で 1 文字消える",
        proof_get(&proof, "filter") == Some("fir"),
        field_or_empty(&proof, "filter"),
    );

    println!("\n[3] Escape で解除");
    key(cdp, "Escape", "Escape", 27, None)?;
    sleep(Duration::from_millis(400));
    let (raw, proof) = state(cdp)?;
    cdp::screenshot(
        cdp,
        &out.join(format!("{prefix}-04-escape-clear.png")),
        None,
        true,
    )?;
    steps.push(step_with_state("escape-clear", &raw, &proof));
    records.record(
        "Esc でフィルタが解除される",
        proof_get(&proof, "filter") == Some(""),
        "",
    );
    records.record(
        "Esc で一覧が全件へ戻る",
        proof_int(&proof, "rows", 0)? == baseline_rows,
        "",
    );

    println!("\n[4] IME composition 'にほんご'（変換中）");
    ime_compose(cdp, "にほんご", 0)?;
    let (raw, proof) = state(cdp)?;
    cdp::screenshot(
        cdp,
        &out.join(format!("{prefix}-05-composing.png")),
        None,
        true,
    )?;
    let crop = filter_crop(&element_rect(cdp, FILTER_SELECTOR)?)?;
    cdp::screenshot(
        cdp,
        &out.join(format!("{prefix}-05-composing-filter.png")),
        Some(&crop),
        true,
    )?;
    steps.push(step_with_state("composing", &raw, &proof));
    records.record(
        "変換中フラグが立つ",
        proof_get(&proof, "ime_composing") == Some("1"),
        "",
    );
    records.record(
        "変換中文字列が入力欄へ表示される",
        proof_get(&proof, "ime_field") == Some("にほんご"),
        field_or_empty(&proof, "ime_field"),
    );
    records.record(
        "変換中は marked range がある",
        proof_get(&proof, "ime_marked") == Some("0:4"),
        field_or_empty(&proof, "ime_marked"),
    );
    records.record(
        "変換中はフィルタを更新しない",
        proof_get(&proof, "filter") == Some(""),
        "",
    );
    records.record(
        "変換中は一覧を絞り込まない",
        proof_int(&proof, "rows", 0)? == baseline_rows,
        "",
    );

    println!("\n[5] compositionupdate '日本語'（変換中）");
    ime_compose(cdp, "日本語", 4)?;
    let (raw, proof) = state(cdp)?;
    cdp::screenshot(
        cdp,
        &out.join(format!("{prefix}-06-composing-update.png")),
        None,
        true,
    )?;
    steps.push(step_with_state("composing-update", &raw, &proof));
    records.record(
        "候補更新が入力欄へ反映される",
        proof_get(&proof, "ime_field") == Some("日本語"),
        field_or_empty(&proof, "ime_field"),
    );
    records.record(
        "候補更新中もフィルタは更新しない",
        proof_get(&proof, "filter") == Some(""),
        "",
    );
    records.record(
        "候補更新中も変換中フラグが立つ",
        proof_get(&proof, "ime_composing") == Some("1"),
        "",
    );

    println!("\n[6] compositionend '日本語'（確定）");
    ime_commit(cdp, "日本語")?;
    let (raw, proof) = state(cdp)?;
    cdp::screenshot(
        cdp,
        &out.join(format!("{prefix}-07-committed.png")),
        None,
        true,
    )?;
    let crop = filter_crop(&element_rect(cdp, FILTER_SELECTOR)?)?;
    cdp::screenshot(
        cdp,
        &out.join(format!("{prefix}-07-committed-filter.png")),
        Some(&crop),
        true,
    )?;
    steps.push(step_with_state("committed", &raw, &proof));
    records.record(
        "確定文字列がフィルタへ反映される",
        proof_get(&proof, "filter") == Some("日本語"),
        field_or_empty(&proof, "filter"),
    );
    records.record(
        "確定後は変換中フラグが下がる",
        proof_get(&proof, "ime_composing") == Some("0"),
        "",
    );
    records.record(
        "確定後は marked range が消える",
        proof_get(&proof, "ime_marked") == Some("-"),
        field_or_empty(&proof, "ime_marked"),
    );
    records.record(
        "確定文字列で一覧が絞り込まれる",
        proof_int(&proof, "rows", 0)? < baseline_rows,
        "",
    );

    println!("\n[7] Escape で解除（確定後）");
    key(cdp, "Escape", "Escape", 27, None)?;
    sleep(Duration::from_millis(400));
    let (raw, proof) = state(cdp)?;
    cdp::screenshot(
        cdp,
        &out.join(format!("{prefix}-08-escape-after-commit.png")),
        None,
        true,
    )?;
    steps.push(step_with_state("escape-after-commit", &raw, &proof));
    records.record(
        "確定後の Esc でフィルタが解除される",
        proof_get(&proof, "filter") == Some(""),
        "",
    );
    records.record(
        "確定後の Esc で入力欄も空になる",
        proof_get(&proof, "ime_field") == Some(""),
        "",
    );
    records.record(
        "確定後の Esc で一覧が全件へ戻る",
        proof_int(&proof, "rows", 0)? == baseline_rows,
        "",
    );

    println!("\n[8] 変換中に Escape（変換破棄）");
    ime_compose(cdp, "にほんご", 0)?;
    let (composing_raw, composing_proof) = state(cdp)?;
    key(cdp, "Escape", "Escape", 27, None)?;
    sleep(Duration::from_millis(500));
    let (raw, proof) = state(cdp)?;
    cdp::screenshot(
        cdp,
        &out.join(format!("{prefix}-09-composing-escape.png")),
        None,
        true,
    )?;
    steps.push(json!({
        "step": "composing-escape",
        "before": {
            "raw": composing_raw,
            "proof": proof_to_value(&composing_proof),
        },
        "raw": raw,
        "proof": proof_to_value(&proof),
    }));
    records.record(
        "変換中は変換中フラグが立つ",
        proof_get(&composing_proof, "ime_composing") == Some("1"),
        "",
    );
    records.record(
        "変換中の Esc でフィルタが空のまま",
        proof_get(&proof, "filter") == Some(""),
        "",
    );
    records.record(
        "変換中の Esc で入力欄が空になる",
        proof_get(&proof, "ime_field") == Some(""),
        "",
    );
    ime_compose(cdp, "かんじ", 0)?;
    ime_commit(cdp, "漢字")?;
    let (raw, proof) = state(cdp)?;
    steps.push(step_with_state("recovered", &raw, &proof));
    records.record(
        "変換破棄後も次の composition が反映される",
        proof_get(&proof, "filter") == Some("漢字"),
        field_or_empty(&proof, "filter"),
    );
    key(cdp, "Escape", "Escape", 27, None)?;
    sleep(Duration::from_millis(400));
    let (raw, proof) = state(cdp)?;
    cdp::screenshot(cdp, &out.join(format!("{prefix}-10-final.png")), None, true)?;
    steps.push(step_with_state("final", &raw, &proof));
    records.record(
        "最終状態でフィルタが解除されている",
        proof_get(&proof, "filter") == Some(""),
        "",
    );

    let exceptions = cdp
        .events()
        .iter()
        .filter(|event| {
            event.get("method").and_then(Value::as_str) == Some("Runtime.exceptionThrown")
        })
        .cloned()
        .collect::<Vec<_>>();
    let mut errors = Vec::new();
    for event in cdp.events() {
        if event.get("method").and_then(Value::as_str) != Some("Log.entryAdded") {
            continue;
        }
        let entry = event
            .get("params")
            .and_then(|params| params.get("entry"))
            .cloned()
            .unwrap_or(Value::Null);
        if entry.get("level").and_then(Value::as_str) == Some("error") {
            errors.push(entry.get("text").cloned().unwrap_or(Value::Null));
        }
    }
    records.record(
        "Runtime 例外が無い",
        exceptions.is_empty(),
        &format!("{} 件", exceptions.len()),
    );
    let sample = Value::Array(errors.iter().take(3).cloned().collect());
    records.record(
        "コンソールエラーが無い",
        errors.is_empty(),
        &format!("{} 件: {}", errors.len(), py_str(&sample)),
    );

    let mut screenshots = Vec::new();
    if let Ok(entries) = std::fs::read_dir(out) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with(&format!("{prefix}-")) && name.ends_with(".png") {
                screenshots.push(name);
            }
        }
    }
    screenshots.sort();
    let failed = records.failed_count();
    let total = records.checks.len();
    let evidence = json!({
        "url": format!("http://127.0.0.1:{http_port}/"),
        "chrome": browser_version,
        "checks": Value::Array(std::mem::take(&mut records.checks)),
        "steps": Value::Array(steps),
        "exceptions": Value::Array(exceptions),
        "console_errors": Value::Array(errors),
        "screenshots": json!(screenshots),
    });
    checks::write_pretty(evidence_path, &evidence)?;
    println!("\nchecks: {}/{} OK", total - failed, total);
    println!("evidence: {}", evidence_path.display());
    Ok(if failed == 0 { 0 } else { 1 })
}

fn run(args: ParsedArgs) -> Result<i32, String> {
    let dist = args::absolute_path(&args.value("dist", "work/gpui-task-manager/web/dist"))?;
    let out = args::absolute_path(&args.value("out", "work/gpui-task-manager/notes/assets"))?;
    let prefix = args.value("prefix", "ime");
    let http_port = args.parse_u16("http-port", "8091")?;
    let cdp_port = args.parse_u16("cdp-port", "9223")?;
    let evidence_path_text = args.value("evidence", "/tmp/ime-evidence.json");
    let evidence_path = PathBuf::from(&evidence_path_text);

    std::fs::create_dir_all(&out)
        .map_err(|error| format!("failed to create {}: {error}", out.display()))?;
    let mut server = StaticServer::start(dist, http_port)?;
    let (mut chrome, browser_version) =
        match start_chrome(cdp_port, Path::new("/tmp/tm-ime-chrome")) {
            Ok(value) => value,
            Err(error) => {
                server.stop();
                return Err(error);
            }
        };
    let result = (|| -> Result<i32, String> {
        let mut cdp = Cdp::connect(&pick_page_target(cdp_port)?)?;
        let outcome = execute(
            &mut cdp,
            http_port,
            &out,
            &prefix,
            &evidence_path,
            &browser_version,
        );
        cdp.close();
        outcome
    })();
    let _ = chrome.kill();
    let _ = chrome.wait();
    server.stop();
    result
}

fn main() {
    let parsed = match args::parse(
        &["dist", "out", "prefix", "http-port", "cdp-port", "evidence"],
        &["self-check", "help"],
    ) {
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
