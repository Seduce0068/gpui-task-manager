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
    center_from_rect, element_center, element_rect, rect_expr, rect_f64, viewport_size,
    CANVAS_SELECTOR, FILTER_SELECTOR, PROOF_EXPR_WEB,
};
use tm_cdp_verify::layout::{
    centers_to_value, column_centers, HEADER_Y, ROOT_PAD, ROW0_CENTER_Y, ROW_H, TOOLBAR_CENTER_Y,
};
use tm_cdp_verify::net::pick_page_target;
use tm_cdp_verify::proof::{
    collect_network, parse_proof_web, proof_get, proof_int, proof_to_value,
};
use tm_cdp_verify::time::local_timestamp;

const HELP: &str = "\
Usage: cdp_verify_web --self-check
       cdp_verify_web [--port 9223] [--url http://127.0.0.1:8091/]
                      [--out ../../notes/assets] [--evidence-out ../verification]
                      [--prefix web-shell] [--label demo] [--wait 5.0]
                      [--expect-agent-error]

Rust port of web/scripts/cdp_verify_web.py.";

fn self_check() -> i32 {
    let mut checker = Checker::new();
    let parsed = parse_proof_web(Some("vw=1440;tick=3;rows=42;filter=a=b;sort=CPU;dir=desc"));
    checker.check(proof_get(&parsed, "vw") == Some("1440"), "vw が解析できる");
    checker.check(
        proof_get(&parsed, "rows") == Some("42"),
        "rows が解析できる",
    );
    checker.check(
        proof_get(&parsed, "filter") == Some("a=b"),
        "値に含まれる '=' が保持される",
    );
    checker.check(
        proof_get(&parsed, "dir") == Some("desc"),
        "末尾のフィールドが解析できる",
    );
    checker.check(
        parse_proof_web(None).is_empty() && parse_proof_web(Some("")).is_empty(),
        "空のフックは空辞書",
    );

    let centers = column_centers(1440.0);
    let expected = ["name", "cpu", "memory", "pid", "user", "status", "threads"];
    checker.check(
        expected.iter().all(|key| centers.contains_key(*key)),
        "全列のクリック中心が計算できる",
    );
    let ordered = expected
        .iter()
        .filter_map(|key| centers.get(*key).copied())
        .collect::<Vec<_>>();
    checker.check(
        ordered.len() == expected.len() && ordered.iter().all(|value| *value > 0.0),
        "列座標が正",
    );
    checker.check(
        ordered.windows(2).all(|window| window[0] <= window[1]),
        "列座標が左から右へ単調増加",
    );
    checker.check(
        column_centers(1440.0) == centers,
        "列座標が決定的に計算される",
    );

    let events = |url: &str, with_auth: bool| -> Vec<Value> {
        let headers = if with_auth {
            json!({"Authorization": "Bearer test-token"})
        } else {
            json!({})
        };
        vec![
            json!({
                "method": "Network.requestWillBeSentExtraInfo",
                "params": {"requestId": "req-1", "headers": headers},
            }),
            json!({
                "method": "Network.requestWillBeSent",
                "params": {"requestId": "req-1", "request": {"method": "GET", "url": url}},
            }),
            json!({
                "method": "Network.requestWillBeSent",
                "params": {
                    "requestId": "req-2",
                    "request": {
                        "method": "OPTIONS",
                        "url": "http://127.0.0.1:18787/api/v1/snapshot",
                    },
                },
            }),
        ]
    };
    let snapshot = "http://127.0.0.1:18787/api/v1/snapshot";
    let clean = collect_network(&events(snapshot, true));
    checker.check(
        clean.get("get_count").and_then(Value::as_u64) == Some(1),
        "スナップショット GET が集計される",
    );
    checker.check(
        clean.get("preflight_count").and_then(Value::as_u64) == Some(1),
        "プリフライト OPTIONS が集計される",
    );
    checker.check(
        clean
            .get("authorization_header_seen")
            .and_then(Value::as_bool)
            == Some(true),
        "Authorization ヘッダが検出される",
    );
    checker.check(
        clean.get("token_in_url").and_then(Value::as_bool) == Some(false),
        "トークン無し URL は正しく判定される",
    );
    let leaked = collect_network(&events(&format!("{snapshot}?token=secret"), false));
    checker.check(
        leaked.get("token_in_url").and_then(Value::as_bool) == Some(true),
        "URL 内の token= が検出される",
    );

    let messages = console_texts(
        &[
            json!({
                "method": "Runtime.consoleAPICalled",
                "params": {"type": "warning", "args": [{"value": "warn"}]},
            }),
            json!({
                "method": "Log.entryAdded",
                "params": {"entry": {"level": "error", "source": "network", "text": "404"}},
            }),
            json!({
                "method": "Runtime.exceptionThrown",
                "params": {"exceptionDetails": {"text": "boom"}},
            }),
        ],
        false,
    );
    let sources = messages
        .iter()
        .map(|message| message.get("source").and_then(Value::as_str).unwrap_or(""))
        .collect::<Vec<_>>();
    checker.check(
        sources == vec!["console", "log", "exception"],
        "コンソール 3 経路が分類される",
    );
    checker.check(
        messages
            .get(2)
            .and_then(|message| message.get("text"))
            .and_then(Value::as_str)
            .map(|text| text.contains("boom"))
            .unwrap_or(false),
        "例外本文が記録される",
    );

    checker.check(
        TOOLBAR_CENTER_Y < HEADER_Y && HEADER_Y < ROW0_CENTER_Y,
        "ヘッダー/行/ツールバーの順序が正しい",
    );
    checker.check(
        PROOF_EXPR_WEB.contains("data-gpui-proof") && PROOF_EXPR_WEB.contains("canvas"),
        "状態フック式が維持されている",
    );

    let rect = json!({
        "left": 10.0, "top": 20.0, "width": 100.0, "height": 40.0,
        "right": 110.0, "bottom": 60.0,
    });
    checker.check(
        center_from_rect(Some(&rect)) == Ok(Some((60.0, 40.0))),
        "rect から中心座標が計算できる",
    );
    checker.check(
        center_from_rect(None) == Ok(None),
        "要素が無い場合は None になる",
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

    let passed = checker.passed();
    checks::print_self_check("cdp_verify_web.py", passed, checker.failures());
    if passed {
        0
    } else {
        1
    }
}

fn push_step(evidence: &mut Value, step: Value) {
    if let Some(array) = evidence.get_mut("steps").and_then(Value::as_array_mut) {
        array.push(step);
    }
}

fn run(args: ParsedArgs) -> Result<i32, String> {
    let port = args.parse_u16("port", "9223")?;
    let url = args.value("url", "http://127.0.0.1:8091/");
    let out_dir = args::absolute_path(&args.value("out", "../../notes/assets"))?;
    let evidence_dir = args::absolute_path(&args.value("evidence-out", "../verification"))?;
    let prefix = args.value("prefix", "web-shell");
    let label = args.value("label", "demo");
    let wait = args.parse_f64("wait", "5.0")?;
    let expect_agent_error = args.flag("expect-agent-error");

    std::fs::create_dir_all(&out_dir)
        .map_err(|error| format!("failed to create {}: {error}", out_dir.display()))?;
    std::fs::create_dir_all(&evidence_dir)
        .map_err(|error| format!("failed to create {}: {error}", evidence_dir.display()))?;

    let mut cdp = Cdp::connect(&pick_page_target(port)?)?;
    cdp.call_no_params("Page.enable")?;
    cdp.call_no_params("Runtime.enable")?;
    cdp.call_no_params("Log.enable")?;
    cdp.call_no_params("Network.enable")?;

    let started_at = local_timestamp();
    let mut evidence = json!({
        "label": label,
        "url": url,
        "started_at": started_at,
        "layout": {
            "row0_center_y": ROW0_CENTER_Y,
            "header_y": HEADER_Y,
            "toolbar_center_y": TOOLBAR_CENTER_Y,
        },
        "steps": [],
    });
    let mut checker = Checker::new();

    cdp.call("Page.navigate", json!({"url": "about:blank"}))?;
    sleep(Duration::from_millis(600));
    cdp.drain()?;
    cdp.call_no_params("Log.clear")?;
    cdp.call_no_params("Runtime.discardConsoleEntries")?;
    cdp.clear_events();
    cdp.call("Page.navigate", json!({"url": url}))?;
    sleep(Duration::from_secs_f64(wait));
    cdp.drain()?;

    let env = cdp.evaluate(PROOF_EXPR_WEB)?;
    evidence["env"] = env.clone();
    let proof = parse_proof_web(env.get("proof").and_then(Value::as_str));
    push_step(
        &mut evidence,
        json!({
            "step": "initial",
            "proof": proof_to_value(&proof),
            "title": env.get("title").cloned().unwrap_or(Value::Null),
        }),
    );
    checker.check(
        !proof.is_empty(),
        "状態フック body[data-gpui-proof] が取得できる",
    );
    if !expect_agent_error {
        checker.check(
            proof_int(&proof, "rows", 0)? > 0,
            "プロセス行が 1 件以上表示される",
        );
    }
    let (vw, vh) = viewport_size(&mut cdp)?;
    checker.check(vw > 0.0 && vh > 0.0, "viewport サイズを DOM から取得できる");
    let canvas_rect = element_rect(&mut cdp, CANVAS_SELECTOR)?;
    let ox = rect_f64(&canvas_rect, "left")?;
    let oy = rect_f64(&canvas_rect, "top")?;
    let cw = rect_f64(&canvas_rect, "width")?;
    let ch = rect_f64(&canvas_rect, "height")?;
    evidence["layout"]["dom_geometry"] = json!({
        "viewport": {"width": vw, "height": vh},
        "canvas_rect": canvas_rect,
        "hook_vw": proof.get("vw").map(|value| json!(value)).unwrap_or(Value::Null),
    });
    let centers = column_centers(vw);
    evidence["layout"]["column_centers"] = centers_to_value(&centers);
    cdp::screenshot(
        &mut cdp,
        &out_dir.join(format!("{prefix}-01-initial-{label}.png")),
        None,
        false,
    )?;

    if expect_agent_error {
        sleep(Duration::from_secs(2));
        cdp.drain()?;
        let env = cdp.evaluate(PROOF_EXPR_WEB)?;
        let proof_error = parse_proof_web(env.get("proof").and_then(Value::as_str));
        push_step(
            &mut evidence,
            json!({
                "step": "agent_error",
                "proof": proof_to_value(&proof_error),
                "title": env.get("title").cloned().unwrap_or(Value::Null),
            }),
        );
        checker.check(
            proof_get(&proof_error, "mode") == Some("live"),
            "エラー時もライブモードのまま（デモへ落ちない）",
        );
        checker.check(
            proof_get(&proof_error, "live_error") == Some("1"),
            "取得失敗がステータスに反映される",
        );
        checker.check(
            proof_get(&proof_error, "rows") == Some("0"),
            "失敗時にデモデータを表示しない",
        );
        cdp::screenshot(
            &mut cdp,
            &out_dir.join(format!("{prefix}-09-agent-error-{label}.png")),
            None,
            false,
        )?;

        let network = collect_network(cdp.events());
        evidence["network"] = network.clone();
        checker.check(
            network.get("token_in_url").and_then(Value::as_bool) == Some(false),
            "トークンがリクエスト URL に含まれない",
        );
        let console = console_texts(cdp.events(), false);
        evidence["console"] = Value::Array(console.clone());
        let benign = console
            .iter()
            .filter(|message| {
                message.get("source").and_then(Value::as_str) == Some("log")
                    && (message.get("type").and_then(Value::as_str) == Some("warning")
                        || py_str(message.get("text").unwrap_or(&Value::Null))
                            .to_lowercase()
                            .contains("failed to load resource"))
            })
            .cloned()
            .collect::<Vec<_>>();
        let severe = console
            .iter()
            .filter(|message| !benign.contains(message))
            .cloned()
            .collect::<Vec<_>>();
        let panic_messages = severe
            .iter()
            .filter(|message| {
                message.get("source").and_then(Value::as_str) == Some("exception")
                    || message.get("type").and_then(Value::as_str) == Some("error")
                    || py_str(message.get("text").unwrap_or(&Value::Null))
                        .to_lowercase()
                        .contains("panicked")
            })
            .cloned()
            .collect::<Vec<_>>();
        evidence["benign_console_count"] = json!(benign.len());
        evidence["panic_or_error_count"] = json!(panic_messages.len());
        evidence["panic_or_errors"] = Value::Array(panic_messages.clone());
        checker.check(
            panic_messages.is_empty(),
            "コンソールに panic / JS 例外はない",
        );
        evidence["failures"] = json!(checker.failures());
        evidence["passed"] = json!(checker.passed());
        evidence["finished_at"] = json!(local_timestamp());
        let evidence_path = evidence_dir.join(format!("{prefix}-evidence-{label}.json"));
        checks::write_pretty(&evidence_path, &evidence)?;
        println!("evidence: {}", evidence_path.display());
        println!("---- console ----");
        for message in &console {
            println!(
                "[{}/{}] {}",
                py_str(message.get("source").unwrap_or(&Value::Null)),
                py_str(message.get("type").unwrap_or(&Value::Null)),
                py_str(message.get("text").unwrap_or(&Value::Null))
            );
        }
        println!("---- checks ----");
        checks::print_checks_result(checker.passed(), checker.failures());
        return Ok(if checker.passed() { 0 } else { 1 });
    }

    let tick_before = proof_int(&proof, "tick", 0)?;
    sleep(Duration::from_millis(2500));
    cdp.drain()?;
    let env = cdp.evaluate(PROOF_EXPR_WEB)?;
    let proof_ticks = parse_proof_web(env.get("proof").and_then(Value::as_str));
    push_step(
        &mut evidence,
        json!({
            "step": "after_ticks",
            "tick_before": tick_before,
            "proof": proof_to_value(&proof_ticks),
        }),
    );
    checker.check(
        proof_int(&proof_ticks, "tick", 0)? > tick_before,
        "1 秒タイマーで tick が増加する",
    );
    cdp::screenshot(
        &mut cdp,
        &out_dir.join(format!("{prefix}-02-after-ticks-{label}.png")),
        None,
        false,
    )?;

    let table_center_x = ox + cw / 2.0;
    let wheel_y = oy + ch * 0.64;
    cdp::wheel(&mut cdp, table_center_x, wheel_y, 400.0)?;
    cdp.drain()?;
    let scroll_env = cdp.evaluate(PROOF_EXPR_WEB)?;
    push_step(
        &mut evidence,
        json!({
            "step": "scroll_down",
            "proof": proof_to_value(&parse_proof_web(
                scroll_env.get("proof").and_then(Value::as_str)
            )),
        }),
    );
    cdp::screenshot(
        &mut cdp,
        &out_dir.join(format!("{prefix}-03-scrolled-{label}.png")),
        None,
        false,
    )?;
    cdp::wheel(&mut cdp, table_center_x, wheel_y, -800.0)?;
    cdp.drain()?;

    let row_y = oy + ROW0_CENTER_Y + 2.0 * ROW_H;
    cdp::click(&mut cdp, ox + ROOT_PAD + 300.0, row_y)?;
    sleep(Duration::from_millis(600));
    cdp.drain()?;
    let env = cdp.evaluate(PROOF_EXPR_WEB)?;
    let proof_click = parse_proof_web(env.get("proof").and_then(Value::as_str));
    push_step(
        &mut evidence,
        json!({
            "step": "row_click",
            "row_y": row_y,
            "proof": proof_to_value(&proof_click),
        }),
    );
    let selected = proof_get(&proof_click, "selected_pid").unwrap_or("-");
    checker.check(
        selected != "-" && !selected.is_empty(),
        "行クリックでプロセスが選択される",
    );
    cdp::screenshot(
        &mut cdp,
        &out_dir.join(format!("{prefix}-04-row-click-{label}.png")),
        None,
        false,
    )?;

    let (filter_x, filter_y, filter_anchor) = match element_center(&mut cdp, FILTER_SELECTOR) {
        Ok((x, y)) => (x, y, FILTER_SELECTOR),
        Err(_) => (
            ox + ROOT_PAD + 170.0,
            oy + TOOLBAR_CENTER_Y,
            "canvas-relative-fallback",
        ),
    };
    push_step(
        &mut evidence,
        json!({
            "step": "filter_anchor",
            "selector": filter_anchor,
            "x": filter_x,
            "y": filter_y,
        }),
    );
    cdp::click(&mut cdp, filter_x, filter_y)?;
    sleep(Duration::from_millis(300));
    cdp::type_text(&mut cdp, "fire")?;
    sleep(Duration::from_millis(500));
    cdp.drain()?;
    let env = cdp.evaluate(PROOF_EXPR_WEB)?;
    let proof_filter = parse_proof_web(env.get("proof").and_then(Value::as_str));
    push_step(
        &mut evidence,
        json!({
            "step": "filter_typed",
            "proof": proof_to_value(&proof_filter),
        }),
    );
    checker.check(
        proof_get(&proof_filter, "filter") == Some("fire"),
        "キー入力が絞り込みに反映される",
    );
    checker.check(
        proof_int(&proof_filter, "rows", 0)? < proof_int(&proof, "rows", 0)?,
        "絞り込みで表示行が減る",
    );
    cdp::screenshot(
        &mut cdp,
        &out_dir.join(format!("{prefix}-05-filter-{label}.png")),
        None,
        false,
    )?;

    cdp::press_key(&mut cdp, "Escape", "Escape", 27)?;
    sleep(Duration::from_millis(400));
    cdp.drain()?;
    let env = cdp.evaluate(PROOF_EXPR_WEB)?;
    let proof_clear = parse_proof_web(env.get("proof").and_then(Value::as_str));
    push_step(
        &mut evidence,
        json!({
            "step": "filter_cleared",
            "proof": proof_to_value(&proof_clear),
        }),
    );
    checker.check(
        proof_get(&proof_clear, "filter") == Some(""),
        "Esc で絞り込みが解除される",
    );

    let cpu_x = ox + centers.get("cpu").copied().unwrap_or(0.0);
    cdp::click(&mut cdp, cpu_x, oy + HEADER_Y)?;
    sleep(Duration::from_millis(400));
    let env = cdp.evaluate(PROOF_EXPR_WEB)?;
    let proof_sort_cpu = parse_proof_web(env.get("proof").and_then(Value::as_str));
    push_step(
        &mut evidence,
        json!({
            "step": "sort_cpu",
            "proof": proof_to_value(&proof_sort_cpu),
        }),
    );
    checker.check(
        proof_get(&proof_sort_cpu, "sort") == Some("CPU"),
        "CPU 列クリックで CPU ソートになる",
    );
    cdp::screenshot(
        &mut cdp,
        &out_dir.join(format!("{prefix}-06-sort-cpu-{label}.png")),
        None,
        false,
    )?;

    cdp::click(&mut cdp, cpu_x, oy + HEADER_Y)?;
    sleep(Duration::from_millis(400));
    let env = cdp.evaluate(PROOF_EXPR_WEB)?;
    let proof_sort_flip = parse_proof_web(env.get("proof").and_then(Value::as_str));
    push_step(
        &mut evidence,
        json!({
            "step": "sort_cpu_flip",
            "proof": proof_to_value(&proof_sort_flip),
        }),
    );
    checker.check(
        proof_get(&proof_sort_flip, "dir") != proof_get(&proof_sort_cpu, "dir"),
        "同じ列の再クリックでソート方向が反転する",
    );

    let name_x = ox + centers.get("name").copied().unwrap_or(0.0);
    cdp::click(&mut cdp, name_x, oy + HEADER_Y)?;
    sleep(Duration::from_millis(400));
    let env = cdp.evaluate(PROOF_EXPR_WEB)?;
    let proof_sort_name = parse_proof_web(env.get("proof").and_then(Value::as_str));
    push_step(
        &mut evidence,
        json!({
            "step": "sort_name",
            "proof": proof_to_value(&proof_sort_name),
        }),
    );
    checker.check(
        proof_get(&proof_sort_name, "sort") == Some("名前"),
        "名前列クリックで名前ソートになる",
    );
    cdp::screenshot(
        &mut cdp,
        &out_dir.join(format!("{prefix}-07-sort-name-{label}.png")),
        None,
        false,
    )?;

    sleep(Duration::from_millis(1200));
    cdp.drain()?;
    let env = cdp.evaluate(PROOF_EXPR_WEB)?;
    push_step(
        &mut evidence,
        json!({
            "step": "final",
            "proof": proof_to_value(&parse_proof_web(
                env.get("proof").and_then(Value::as_str)
            )),
            "title": env.get("title").cloned().unwrap_or(Value::Null),
        }),
    );
    cdp::screenshot(
        &mut cdp,
        &out_dir.join(format!("{prefix}-08-final-{label}.png")),
        None,
        false,
    )?;

    let network = collect_network(cdp.events());
    evidence["network"] = network.clone();
    checker.check(
        network.get("token_in_url").and_then(Value::as_bool) == Some(false),
        "トークンがリクエスト URL に含まれない",
    );
    if label == "live" {
        checker.check(
            network
                .get("get_count")
                .and_then(Value::as_u64)
                .unwrap_or(0)
                >= 1,
            "スナップショット GET が発行される",
        );
        let authorized = network
            .get("authorization_header_seen")
            .and_then(Value::as_bool)
            == Some(true);
        let preflight = network
            .get("preflight_count")
            .and_then(Value::as_u64)
            .unwrap_or(0)
            >= 1;
        checker.check(
            authorized || preflight,
            "Authorization ヘッダが送られる（またはプリフライトが観測される）",
        );
    }

    let console = console_texts(cdp.events(), false);
    evidence["console"] = Value::Array(console.clone());
    let is_benign = |message: &Value| -> bool {
        let text = py_str(message.get("text").unwrap_or(&Value::Null)).to_lowercase();
        let source = message.get("source").and_then(Value::as_str).unwrap_or("");
        if source == "log" && text.contains("failed to load resource") {
            return true;
        }
        source == "log" && message.get("type").and_then(Value::as_str) == Some("warning")
    };
    let benign = console
        .iter()
        .filter(|message| is_benign(message))
        .cloned()
        .collect::<Vec<_>>();
    let severe = console
        .iter()
        .filter(|message| !is_benign(message))
        .cloned()
        .collect::<Vec<_>>();
    let panic_messages = severe
        .iter()
        .filter(|message| {
            let text = py_str(message.get("text").unwrap_or(&Value::Null)).to_lowercase();
            message.get("source").and_then(Value::as_str) == Some("exception")
                || message.get("type").and_then(Value::as_str) == Some("error")
                || text.contains("panicked")
                || text.contains("unreachable executed")
        })
        .cloned()
        .collect::<Vec<_>>();
    evidence["benign_console_count"] = json!(benign.len());
    evidence["panic_or_error_count"] = json!(panic_messages.len());
    evidence["panic_or_errors"] = Value::Array(panic_messages.clone());
    checker.check(
        panic_messages.is_empty(),
        "コンソールに panic / JS 例外がない",
    );

    evidence["failures"] = json!(checker.failures());
    evidence["passed"] = json!(checker.passed());
    evidence["finished_at"] = json!(local_timestamp());
    let evidence_path = evidence_dir.join(format!("{prefix}-evidence-{label}.json"));
    checks::write_pretty(&evidence_path, &evidence)?;
    println!("evidence: {}", evidence_path.display());
    println!("---- console ----");
    for message in &console {
        println!(
            "[{}/{}] {}",
            py_str(message.get("source").unwrap_or(&Value::Null)),
            py_str(message.get("type").unwrap_or(&Value::Null)),
            py_str(message.get("text").unwrap_or(&Value::Null))
        );
    }
    println!("---- checks ----");
    checks::print_checks_result(checker.passed(), checker.failures());
    cdp.close();
    Ok(if checker.passed() { 0 } else { 1 })
}

fn main() {
    let parsed = match args::parse(
        &[
            "port",
            "url",
            "out",
            "evidence-out",
            "prefix",
            "label",
            "wait",
        ],
        &["self-check", "expect-agent-error", "help"],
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
