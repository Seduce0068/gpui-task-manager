// SPDX-License-Identifier: AGPL-3.0-or-later
#![forbid(unsafe_code)]

use serde_json::{json, Value};
use std::thread::sleep;
use std::time::Duration;
use tm_cdp_verify::args::{self, ParsedArgs};
use tm_cdp_verify::cdp::{self, Cdp};
use tm_cdp_verify::checks::{self, Checker};
use tm_cdp_verify::console::{console_texts, py_str};
use tm_cdp_verify::dom::{
    center_from_rect, element_rect, rect_expr, relative_point, CANVAS_SELECTOR, ENV_PROBE,
    FILTER_SELECTOR,
};
use tm_cdp_verify::layout::{POC_BUTTON_POINT, POC_ROW_POINT, POC_SEARCH_POINT, POC_WHEEL_POINT};
use tm_cdp_verify::net::pick_page_target;
use tm_cdp_verify::time::local_timestamp;

const HELP: &str = "\
Usage: cdp_verify --self-check
       cdp_verify [--port 9222] [--url http://127.0.0.1:8090/]
                   [--out ../notes/assets] [--prefix wasm-spike]
                   [--label default] [--wait 5.0]

Rust port of poc-wasm/scripts/cdp_verify.py.";

fn self_check() -> i32 {
    let mut checker = Checker::new();
    let rect = json!({
        "left": 10.0, "top": 20.0, "width": 1200.0, "height": 800.0,
        "right": 1210.0, "bottom": 820.0,
    });
    checker.check(
        center_from_rect(Some(&rect)) == Ok(Some((610.0, 420.0))),
        "rect から中心座標が計算できる",
    );
    checker.check(
        center_from_rect(None) == Ok(None),
        "要素が無い場合は None になる",
    );
    checker.check(
        relative_point(&rect, POC_WHEEL_POINT.0, POC_WHEEL_POINT.1) == Ok((610.0, 490.0)),
        "DOM rect 比率からスクロール座標が計算できる",
    );
    checker.check(
        relative_point(&rect, POC_ROW_POINT.0, POC_ROW_POINT.1) == Ok((410.0, 416.0)),
        "DOM rect 比率から行クリック座標が計算できる",
    );
    checker.check(
        relative_point(&rect, POC_BUTTON_POINT.0, POC_BUTTON_POINT.1) == Ok((1090.0, 642.0)),
        "DOM rect 比率からボタン座標が計算できる",
    );
    checker.check(
        CANVAS_SELECTOR == "canvas" && FILTER_SELECTOR == "textarea",
        "DOM セレクタが維持されている",
    );
    let dom_expr = rect_expr(FILTER_SELECTOR);
    checker.check(
        dom_expr.contains("querySelector") && dom_expr.contains("\"textarea\""),
        "rect 取得式にセレクタが埋め込まれる",
    );
    checker.check(
        dom_expr.contains("getBoundingClientRect"),
        "getBoundingClientRect で DOM 座標を取得する",
    );
    checker.check(
        ENV_PROBE.contains("data-gpui-proof"),
        "DOM 状態フック式が維持されている",
    );

    let passed = checker.passed();
    checks::print_self_check("cdp_verify.py", passed, checker.failures());
    if passed {
        0
    } else {
        1
    }
}

fn evaluate_title(cdp: &mut Cdp) -> Result<Value, String> {
    cdp.evaluate("document.title")
}

fn evaluate_proof(cdp: &mut Cdp) -> Result<Value, String> {
    cdp.evaluate("document.body.getAttribute('data-gpui-proof')")
}

fn run(args: ParsedArgs) -> Result<i32, String> {
    let port = args.parse_u16("port", "9222")?;
    let url = args.value("url", "http://127.0.0.1:8090/");
    let out_dir = args::absolute_path(&args.value("out", "../notes/assets"))?;
    let prefix = args.value("prefix", "wasm-spike");
    let label = args.value("label", "default");
    let wait = args.parse_f64("wait", "5.0")?;

    std::fs::create_dir_all(&out_dir)
        .map_err(|error| format!("failed to create {}: {error}", out_dir.display()))?;
    let started_at = local_timestamp();

    let mut cdp = Cdp::connect(&pick_page_target(port)?)?;
    cdp.call_no_params("Page.enable")?;
    cdp.call_no_params("Runtime.enable")?;
    cdp.call_no_params("Log.enable")?;

    cdp.call("Page.navigate", json!({"url": url}))?;
    sleep(Duration::from_secs_f64(wait));
    cdp.drain()?;

    let env = cdp.evaluate_with_await(ENV_PROBE, false)?;
    let canvas_rect = element_rect(&mut cdp, CANVAS_SELECTOR)?;
    let layout = json!({"canvas_rect": canvas_rect});
    let mut steps = Vec::new();

    let title_initial = evaluate_title(&mut cdp)?;
    let proof_initial = evaluate_proof(&mut cdp)?;
    let dom_html = cdp.evaluate("document.documentElement.outerHTML")?;
    steps.push(json!({
        "step": "initial",
        "title": title_initial,
        "proof": proof_initial,
        "dom_html": dom_html,
    }));
    cdp::screenshot(
        &mut cdp,
        &out_dir.join(format!("{prefix}-01-initial.png")),
        None,
        false,
    )?;

    sleep(Duration::from_millis(2500));
    cdp.drain()?;
    let title_after_ticks = evaluate_title(&mut cdp)?;
    let proof_after_ticks = evaluate_proof(&mut cdp)?;
    steps.push(json!({
        "step": "after_ticks",
        "title": title_after_ticks,
        "proof": proof_after_ticks,
    }));
    cdp::screenshot(
        &mut cdp,
        &out_dir.join(format!("{prefix}-02-after-ticks.png")),
        None,
        false,
    )?;

    let (scroll_x, scroll_y) = relative_point(&canvas_rect, POC_WHEEL_POINT.0, POC_WHEEL_POINT.1)?;
    cdp::wheel(&mut cdp, scroll_x, scroll_y, 360.0)?;
    cdp.drain()?;
    steps.push(json!({
        "step": "scroll_down",
        "title": evaluate_title(&mut cdp)?,
    }));
    cdp::screenshot(
        &mut cdp,
        &out_dir.join(format!("{prefix}-03-scrolled.png")),
        None,
        false,
    )?;
    cdp::wheel(&mut cdp, scroll_x, scroll_y, -720.0)?;
    cdp.drain()?;

    let (row_x, row_y) = relative_point(&canvas_rect, POC_ROW_POINT.0, POC_ROW_POINT.1)?;
    cdp::click(&mut cdp, row_x, row_y)?;
    sleep(Duration::from_millis(600));
    cdp.drain()?;
    steps.push(json!({
        "step": "row_click",
        "title": evaluate_title(&mut cdp)?,
        "proof": evaluate_proof(&mut cdp)?,
    }));
    cdp::screenshot(
        &mut cdp,
        &out_dir.join(format!("{prefix}-04-row-click.png")),
        None,
        false,
    )?;

    let (search_x, search_y, search_anchor) = match element_rect(&mut cdp, FILTER_SELECTOR)
        .and_then(|rect| center_from_rect(Some(&rect)))
        .and_then(|center| {
            center.ok_or_else(|| format!("DOM 要素の座標が取得できません: {FILTER_SELECTOR}"))
        }) {
        Ok((x, y)) => (x, y, FILTER_SELECTOR),
        Err(_) => {
            let (x, y) = relative_point(&canvas_rect, POC_SEARCH_POINT.0, POC_SEARCH_POINT.1)?;
            (x, y, "canvas-relative-fallback")
        }
    };
    steps.push(json!({
        "step": "search_anchor",
        "selector": search_anchor,
        "x": search_x,
        "y": search_y,
    }));
    cdp::click(&mut cdp, search_x, search_y)?;
    sleep(Duration::from_millis(400));
    cdp::type_text(&mut cdp, "http")?;
    sleep(Duration::from_millis(500));
    cdp.drain()?;
    steps.push(json!({
        "step": "search_typed",
        "title": evaluate_title(&mut cdp)?,
        "proof": evaluate_proof(&mut cdp)?,
    }));
    cdp::screenshot(
        &mut cdp,
        &out_dir.join(format!("{prefix}-05-search-typed.png")),
        None,
        false,
    )?;

    cdp::press_key(&mut cdp, "Backspace", "Backspace", 8)?;
    cdp::press_key(&mut cdp, "Backspace", "Backspace", 8)?;
    sleep(Duration::from_millis(400));
    cdp.drain()?;
    steps.push(json!({
        "step": "search_backspace",
        "title": evaluate_title(&mut cdp)?,
        "proof": evaluate_proof(&mut cdp)?,
    }));
    cdp::screenshot(
        &mut cdp,
        &out_dir.join(format!("{prefix}-06-search-backspace.png")),
        None,
        false,
    )?;

    let (button_x, button_y) =
        relative_point(&canvas_rect, POC_BUTTON_POINT.0, POC_BUTTON_POINT.1)?;
    cdp::click(&mut cdp, button_x, button_y)?;
    sleep(Duration::from_millis(500));
    cdp.drain()?;
    steps.push(json!({
        "step": "button_click",
        "title": evaluate_title(&mut cdp)?,
        "proof": evaluate_proof(&mut cdp)?,
    }));
    cdp::screenshot(
        &mut cdp,
        &out_dir.join(format!("{prefix}-07-button-click.png")),
        None,
        false,
    )?;

    sleep(Duration::from_secs(2));
    cdp.drain()?;
    steps.push(json!({
        "step": "final",
        "title": evaluate_title(&mut cdp)?,
        "proof": evaluate_proof(&mut cdp)?,
    }));
    cdp::screenshot(
        &mut cdp,
        &out_dir.join(format!("{prefix}-08-final.png")),
        None,
        false,
    )?;

    let console = console_texts(cdp.events(), true);
    let raw_event_count = cdp.events().len();
    let evidence = json!({
        "label": label,
        "url": url,
        "started_at": started_at,
        "steps": Value::Array(steps.clone()),
        "env": env,
        "layout": layout,
        "console": Value::Array(console.clone()),
        "raw_event_count": raw_event_count,
        "finished_at": local_timestamp(),
    });
    let evidence_path = out_dir.join(format!("{prefix}-evidence-{label}.json"));
    checks::write_pretty(&evidence_path, &evidence)?;
    println!("evidence: {}", evidence_path.display());
    println!("---- env ----");
    println!(
        "{}",
        serde_json::to_string_pretty(&env).unwrap_or_else(|_| "null".to_string())
    );
    println!("---- console ----");
    for message in &console {
        println!(
            "[{}/{}] {}",
            py_str(message.get("source").unwrap_or(&Value::Null)),
            py_str(message.get("type").unwrap_or(&Value::Null)),
            py_str(message.get("text").unwrap_or(&Value::Null))
        );
    }
    println!("---- steps ----");
    for step in &steps {
        println!(
            "{}",
            serde_json::to_string(step).unwrap_or_else(|_| "null".to_string())
        );
    }
    cdp.close();
    Ok(0)
}

fn main() {
    let parsed = match args::parse(
        &["port", "url", "out", "prefix", "label", "wait"],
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
